use super::*;
use std::collections::BTreeSet;

type Reply = Box<dyn FnOnce(Result<String, String>)>;

struct Results {
    reply: Option<Reply>,
    items: Vec<String>,
    remaining: usize,
    bytes: usize,
}

impl Results {
    fn finish(&mut self, slot: usize, result: Result<String, String>) {
        if self.reply.is_none() {
            return;
        }
        let answer = match result {
            Err(error) => Err(error),
            Ok(item) if self.bytes + item.len() > 1024 * 1024 => {
                Err("Script result exceeds 1 MiB.".into())
            }
            Ok(item) => {
                self.bytes += item.len();
                self.items[slot] = item;
                self.remaining -= 1;
                if self.remaining != 0 {
                    return;
                }
                Ok(format!("[{}]", self.items.join(",")))
            }
        };
        self.reply.take().unwrap()(answer);
    }
}

impl Browser {
    pub fn inject_script(
        &mut self,
        injection: ScriptInjection,
        reply: impl FnOnce(Result<String, String>) + 'static,
    ) {
        self.inject_frames(injection, vec![], reply);
    }

    pub fn inject_frames(
        &mut self,
        injection: ScriptInjection,
        mut frames: Vec<ScriptFrame>,
        reply: impl FnOnce(Result<String, String>) + 'static,
    ) {
        let Some(page) = self.page.as_mut() else {
            return reply(Err("No page in this tab.".into()));
        };
        let Some(provider) = page.runtime.content_provider.clone().filter(|provider| {
            page.runtime.content_revision == injection.revision
                && provider.revision() == injection.revision
        }) else {
            return reply(Err("Extension access changed. Reload this tab.".into()));
        };
        if !self
            .current_url
            .as_ref()
            .is_some_and(|url| url.to_string() == injection.url)
        {
            return reply(Err("The tab navigated before the script ran.".into()));
        }
        let document = page
            .runtime
            .content_document_id
            .get_or_insert_with(crate::script::new_document_id);
        if let Some(expected) = &injection.document_id
            && (!frames.is_empty() || !expected.eq_ignore_ascii_case(document))
        {
            return reply(Err("The target document is no longer active.".into()));
        }
        if frames.is_empty() {
            frames.push(ScriptFrame {
                frame_id: 0,
                document_id: document.clone(),
                url: injection.url.clone(),
            });
        }
        let mut ids = BTreeSet::new();
        let mut manifest = None;
        // check every explicit target before any script can change the page
        for frame in &frames {
            let Some(site) = self.injection_site(frame) else {
                return reply(Err("The target document is no longer active.".into()));
            };
            let Some(allowed) =
                provider.injection_manifest(&injection.extension_id, &site, injection.revision)
            else {
                return reply(Err("The extension cannot script this page.".into()));
            };
            if !ids.insert(frame.frame_id) {
                return reply(Err("Repeated target frame.".into()));
            }
            manifest.get_or_insert(allowed);
        }
        let manifest = manifest.unwrap();
        frames.sort_by_key(|frame| frame.frame_id != 0);
        let answers = Rc::new(RefCell::new(Results {
            reply: Some(Box::new(reply)),
            items: vec![String::new(); frames.len()],
            remaining: frames.len(),
            bytes: 0,
        }));
        for (index, frame) in frames.iter().enumerate() {
            if answers.borrow().reply.is_none() {
                break;
            }
            let collected = answers.clone();
            let callback: Reply =
                Box::new(move |result| collected.borrow_mut().finish(index, result));
            let mut pending = Some(callback);
            self.run_in_document(frame, &injection, &provider, &manifest, &mut pending);
            if let Some(failed) = pending {
                failed(Err("The target document is no longer active.".into()));
            }
        }
        if let Err(error) = self.process_pending_navigation()
            && let Some(page) = &mut self.page
        {
            page.runtime.report(error.to_string());
        }
    }

    fn injection_site(&self, frame: &ScriptFrame) -> Option<AppUrl> {
        let page = self.page.as_ref()?;
        if page.runtime.has_script_frame(frame) {
            return match frame.url.as_str() {
                "about:blank" | "about:srcdoc" => self.current_url.clone(),
                _ => AppUrl::parse_web(&frame.url).ok(),
            };
        }
        page.embedded
            .borrow()
            .values()
            .find_map(|embedded| embedded.browser().injection_site(frame))
    }

    fn run_in_document(
        &mut self,
        frame: &ScriptFrame,
        injection: &ScriptInjection,
        provider: &Arc<dyn ContentScripts>,
        manifest: &serde_json::Value,
        reply: &mut Option<Reply>,
    ) {
        let Some(page) = self.page.as_ref() else {
            return;
        };
        if !page.runtime.has_script_frame(frame) {
            let page = self.page.as_mut().unwrap();
            for embedded in page.embedded.get_mut().values_mut() {
                embedded
                    .browser_mut()
                    .run_in_document(frame, injection, provider, manifest, reply);
                if reply.is_none() {
                    break;
                }
            }
            return;
        }
        let world = (!injection.main_world
            && !page.runtime.has_content_world(&injection.extension_id))
        .then(|| {
            self.new_content_world(
                page.document.clone(),
                self.current_url.clone().unwrap(),
                page.layout_inputs.clone(),
                page.runtime.policy.clone(),
                provider,
                injection.revision,
            )
        });
        let runtime = &mut self.page.as_mut().unwrap().runtime;
        runtime.inject_script(injection, frame, world, manifest, reply.take().unwrap());
    }
}
