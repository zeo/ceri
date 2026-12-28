use super::*;
use crate::{ContentScript, ScriptTiming};

impl ScriptRuntime {
    pub(crate) fn install_content_scripts(
        &mut self,
        scripts: Vec<ContentScript>,
        make_world: impl Fn() -> Box<Self>,
    ) {
        for script in scripts {
            if script.js.is_empty() {
                continue;
            }
            if !script.main_world
                && !self
                    .content_worlds
                    .iter()
                    .any(|world| world.id == script.extension_id)
            {
                let mut runtime = make_world();
                runtime.is_content_script = true;
                runtime.begin_loading();
                let id = script.extension_id.clone();
                let setup = format!(
                    r#"
                    ((id, manifest) => {{
                        globalThis.chrome = {{ runtime: {{
                            id,
                            getManifest() {{ return JSON.parse(manifest) }},
                            getURL(path) {{
                                return "chrome-extension://" + id + "/" + String(path).replace(/^\/+/, "")
                            }}
                        }} }};
                    }})({},{});
                "#,
                    serde_json::Value::String(id.clone()),
                    serde_json::Value::String(script.manifest.to_string())
                );
                if let Err(error) = runtime.execute(&setup) {
                    self.report(format!("Could not initialize extension {id}: {error}"));
                    continue;
                }
                self.content_worlds.push(ContentWorld { id, runtime });
            }
            self.content_scripts.push(script);
        }
        if self
            .content_scripts
            .iter()
            .any(|script| script.timing == ScriptTiming::Start)
        {
            // the parser has reached the root but neither the head nor the body
            let mut held = Vec::new();
            {
                let mut document = self.document.borrow_mut();
                if let Some(root) = document.document_element() {
                    for child in document.children(root).to_vec() {
                        document.remove(child);
                        held.push((root, child));
                    }
                    document.take_orphans();
                }
            }
            self.unparsed.push(held);
            self.run_content_scripts(ScriptTiming::Start);
            self.parse_on();
        }
    }

    pub(crate) fn run_content_scripts(&mut self, timing: ScriptTiming) {
        if self.content_scripts.is_empty() {
            return;
        }
        for script in std::mem::take(&mut self.content_scripts) {
            if script.timing != timing {
                self.content_scripts.push(script);
                continue;
            }
            for js in script.js {
                let target = if script.main_world {
                    &mut *self
                } else {
                    let Some(world) = self
                        .content_worlds
                        .iter_mut()
                        .find(|world| world.id == script.extension_id)
                    else {
                        break;
                    };
                    world.runtime.ready_state.set(self.ready_state.get());
                    &mut *world.runtime
                };
                if let Err(error) = target.execute_reporting(&js) {
                    self.report(format!("Extension {}: {error}", script.extension_id));
                }
                if !script.main_world
                    && let Err(error) = self.drain_microtasks()
                {
                    self.report(error.to_string());
                }
            }
        }
    }

    pub(super) fn stop_content_observers(&mut self) {
        let _heap = heap::enter(self.heap_id);
        self.content_journal = None;
        self.observing_mutations = false;
        self.observers.clear();
        self.observers_turn = None;
        self.slots = Default::default();
        self.report("Extension observer delivery limit exceeded");
    }

    pub(super) fn drain_content_scripts(&mut self) -> Result<bool, ScriptError> {
        let mut ran = false;
        let mut inserted = Vec::new();
        for world in &mut self.content_worlds {
            let runtime = &mut world.runtime;
            if runtime.has_mutations() || runtime.mutation_records_waiting() {
                if let Err(error) = runtime.drain_microtasks() {
                    runtime.report(error.to_string());
                    runtime.stop_content_observers();
                }
                ran = true;
            }
            inserted.append(&mut runtime.content_insertions);
        }
        self.run_element_reactions()?;
        for (node, source) in inserted {
            self.start_script(node, source);
            ran = true;
        }
        Ok(ran || self.has_mutations() || !self.microtasks.is_empty())
    }
}
