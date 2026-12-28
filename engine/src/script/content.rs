use super::*;
use crate::{Capabilities, ContentScript, ContentScripts, Grant, ScriptTiming};

#[derive(Default)]
pub(super) struct StorageChanges {
    messages: Vec<String>,
    bytes: usize,
    overflow: bool,
}

impl ContentWorld {
    pub(super) fn pump(&mut self) -> Result<usize, ScriptError> {
        let mut processed = self.runtime.pump()?;
        if let Some(changes) = &self.changes {
            // take one batch so listener writes wait for the next turn
            let batch = std::mem::take(&mut *changes.lock().unwrap());
            if batch.overflow {
                self.runtime.report("Extension storage change queue full");
            }
            for payload in batch.messages {
                processed += self.runtime.dispatch_host_event("changed", &payload)?;
            }
        }
        Ok(processed)
    }

    fn install_storage(
        &mut self,
        provider: &dyn ContentScripts,
        revision: u64,
    ) -> Result<(), ScriptError> {
        let runtime = &mut self.runtime;
        let queue = Arc::new(Mutex::new(StorageChanges::default()));
        let weak = Arc::downgrade(&queue);
        let wake = runtime.socket_waker();
        let changed = Arc::new(move |payload: String| {
            let Some(queue) = weak.upgrade() else {
                return;
            };
            let mut batch = queue.lock().unwrap();
            let empty = batch.messages.is_empty() && !batch.overflow;
            if batch.messages.len() >= 1024
                || batch.bytes + payload.len() > crate::bridge::STORAGE_QUEUE_BYTES
            {
                batch.overflow = true;
            } else {
                batch.bytes += payload.len();
                batch.messages.push(payload);
            }
            drop(batch);
            if empty && let Some(wake) = &wake {
                wake();
            }
        });
        let Some(router) =
            provider.storage(&self.id, &runtime.location.borrow(), revision, changed)
        else {
            return Ok(());
        };
        self.changes = Some(queue);
        let origin = runtime.location.borrow().origin().to_owned();
        let capabilities = Capabilities::default().grant(Grant {
            windows: vec![self.id.clone()],
            origins: vec![origin.clone()],
            commands: ["get", "getKeys", "getBytesInUse", "set", "remove", "clear"]
                .map(str::to_string)
                .into(),
        });
        runtime.set_host_bridge(
            HostBridge::new(router, capabilities, &self.id),
            origin,
            runtime.socket_waker(),
        );
        let _heap = heap::enter(runtime.heap_id);
        let install = runtime.eval_script_value(include_str!("content_storage.js"))?;
        runtime.call(
            install,
            vec![
                Value::builtin(Builtin::CeriInvoke),
                Value::builtin(Builtin::CeriListen),
                Value::builtin(Builtin::CeriEmit),
            ],
        )?;
        Ok(())
    }
}

impl ScriptRuntime {
    pub(crate) fn install_content_scripts(
        &mut self,
        scripts: Vec<ContentScript>,
        provider: &dyn ContentScripts,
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
                let mut world = ContentWorld {
                    id,
                    runtime,
                    changes: None,
                };
                if let Err(error) = world
                    .runtime
                    .execute(&setup)
                    .and_then(|_| world.install_storage(provider, self.content_revision))
                {
                    self.report(format!(
                        "Could not initialize extension {}: {error}",
                        world.id
                    ));
                    continue;
                }
                self.content_worlds.push(world);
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
