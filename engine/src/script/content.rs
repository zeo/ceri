use super::*;
use crate::{Capabilities, ContentScript, ContentScripts, Grant, ScriptTiming};

pub(crate) fn extension_address(reference: &str) -> Option<String> {
    const PREFIX: &str = "chrome-extension://";
    let reference = reference.trim();
    if !reference.get(..PREFIX.len())?.eq_ignore_ascii_case(PREFIX) {
        return None;
    }
    let url = crate::weburl::Url::parse(reference, None)?;
    if url.hostname().is_empty()
        || !url.username().is_empty()
        || !url.password().is_empty()
        || url.port().is_some()
    {
        return None;
    }
    Some(url.to_string())
}

fn file_range(value: &str, len: usize) -> Option<std::ops::Range<usize>> {
    let (unit, range) = value.split_once('=')?;
    let (start, end) = range.trim().split_once('-')?;
    if !unit.trim().eq_ignore_ascii_case("bytes")
        || !start.bytes().chain(end.bytes()).all(|b| b.is_ascii_digit())
    {
        return None;
    }
    let (start, end) = if start.is_empty() {
        (len.saturating_sub(end.parse().ok()?), len)
    } else {
        let end = if end.is_empty() {
            len
        } else {
            end.parse::<usize>().ok()?.saturating_add(1).min(len)
        };
        (start.parse().ok()?, end)
    };
    (start < end).then_some(start..end)
}

pub(super) fn extension_commands(manifest: &serde_json::Value) -> Vec<String> {
    let mut commands = vec![
        "network.fetch",
        "runtime.setUninstallURL",
        "tabs.query",
        "tabs.get",
        "tabs.getCurrent",
        "tabs.create",
        "tabs.update",
        "tabs.remove",
        "tabs.reload",
        "tabs.sendMessage",
        "permissions.getAll",
        "permissions.contains",
        "permissions.request",
        "permissions.remove",
    ];
    if manifest["permissions"]
        .as_array()
        .is_some_and(|permissions| permissions.iter().any(|name| name == "alarms"))
    {
        commands.extend([
            "alarms.create",
            "alarms.clear",
            "alarms.clearAll",
            "alarms.get",
            "alarms.getAll",
        ]);
    }
    if manifest["manifest_version"] == 3
        && manifest["permissions"]
            .as_array()
            .is_some_and(|permissions| permissions.iter().any(|name| name == "scripting"))
    {
        commands.extend([
            "scripting.registerContentScripts",
            "scripting.getRegisteredContentScripts",
            "scripting.updateContentScripts",
            "scripting.unregisterContentScripts",
        ]);
    }
    if manifest["action"].is_object() {
        commands.extend([
            "action.getUserSettings",
            "action.setBadgeText",
            "action.getBadgeText",
            "action.setBadgeBackgroundColor",
            "action.getBadgeBackgroundColor",
            "action.setBadgeTextColor",
            "action.getBadgeTextColor",
            "action.setTitle",
            "action.getTitle",
            "action.enable",
            "action.disable",
            "action.isEnabled",
        ]);
    }
    commands.into_iter().map(str::to_string).collect()
}

pub(super) fn storage_commands() -> Vec<String> {
    ["get", "getKeys", "getBytesInUse", "set", "remove", "clear"]
        .into_iter()
        .flat_map(|name| {
            [
                name.to_string(),
                format!("sync.{name}"),
                format!("session.{name}"),
            ]
        })
        .chain(["local", "sync", "session"].map(|area| format!("{area}.setAccessLevel")))
        .collect()
}

#[derive(Default)]
pub(super) struct ContentEvents {
    resting: bool,
    messages: Vec<(&'static str, String)>,
    bytes: usize,
    overflow: bool,
}

impl ContentWorld {
    pub(super) fn set_active(&self, active: bool) {
        if let Some(channel) = &self.channel {
            if let Some(events) = &self.events {
                let mut batch = events.lock().unwrap();
                batch.resting = !active;
                if !active {
                    batch.messages.retain(|(name, _)| *name != "message");
                    batch.bytes = batch
                        .messages
                        .iter()
                        .map(|(_, payload)| payload.len())
                        .sum();
                }
            }
            channel.set_active(active);
        }
    }

    pub(super) fn pump(&mut self) -> Result<usize, ScriptError> {
        let mut processed = self.runtime.pump()?;
        if let Some(events) = &self.events {
            // take one batch so listener writes wait for the next turn
            let batch = std::mem::take(&mut *events.lock().unwrap());
            if batch.overflow {
                self.runtime.report("Extension event queue full");
            }
            for (name, payload) in batch.messages {
                processed += self.runtime.dispatch_host_event(name, &payload)?;
            }
        }
        Ok(processed)
    }

    fn install_apis(
        &mut self,
        provider: &dyn ContentScripts,
        revision: u64,
        document_id: &str,
    ) -> Result<(), ScriptError> {
        let runtime = &mut self.runtime;
        let queue = Arc::new(Mutex::new(ContentEvents::default()));
        let weak = Arc::downgrade(&queue);
        let wake = runtime.socket_waker();
        let enqueue = move |name: &'static str, payload: String| {
            let Some(queue) = weak.upgrade() else {
                return false;
            };
            let mut batch = queue.lock().unwrap();
            if batch.resting && name == "message" {
                return false;
            }
            let empty = batch.messages.is_empty() && !batch.overflow;
            let accepted = batch.messages.len() < 1024
                && batch.bytes + payload.len() <= crate::bridge::STORAGE_QUEUE_BYTES;
            if accepted {
                batch.bytes += payload.len();
                batch.messages.push((name, payload));
            } else {
                batch.overflow = true;
            }
            drop(batch);
            if empty && let Some(wake) = &wake {
                wake();
            }
            accepted
        };
        let change = enqueue.clone();
        let changed = Arc::new(move |payload| {
            change("changed", payload);
        });
        let client = crate::ContentScriptClient {
            document_id: document_id.to_owned(),
            changed: changed.clone(),
            message: Arc::new(move |payload| enqueue("message", payload.to_string())),
        };
        let router: Option<Rc<dyn crate::CommandRouter>> = {
            let url = runtime.location.borrow();
            self.channel = provider.open_channel(&self.id, &url, revision, client);
            match &self.channel {
                Some(channel) => Some(channel.clone()),
                None => provider.storage(&self.id, &url, revision, changed),
            }
        };
        let storage = router.is_some() && provider.has_storage(&self.id);
        if router.is_some() {
            self.events = Some(queue);
        }
        runtime.install_extension_client(
            &self.id,
            router,
            storage,
            provider.messaging(&self.id),
            None,
        )
    }
}

impl ScriptRuntime {
    pub(crate) fn install_extension_page(
        &mut self,
        id: &str,
        manifest: &serde_json::Value,
        messages: &BTreeMap<String, String>,
        router: Rc<dyn crate::CommandRouter>,
    ) -> Result<(), ScriptError> {
        let origin = format!("chrome-extension://{id}");
        if !self.is_extension() || self.location.borrow().origin() != origin {
            return Err(runtime_error("invalid extension page origin"));
        }
        self.install_extension_runtime(id, manifest, messages)?;
        let storage = manifest["permissions"]
            .as_array()
            .is_some_and(|permissions| permissions.iter().any(|name| name == "storage"));
        let messaging = manifest["background"]["service_worker"]
            .as_str()
            .is_some_and(|path| !path.is_empty());
        self.install_extension_client(id, Some(router), storage, messaging, Some(manifest))
    }

    fn install_extension_client(
        &mut self,
        id: &str,
        router: Option<Rc<dyn crate::CommandRouter>>,
        storage: bool,
        messaging: bool,
        page: Option<&serde_json::Value>,
    ) -> Result<(), ScriptError> {
        let connected = router.is_some();
        if let Some(router) = router {
            let mut commands = if storage {
                storage_commands()
            } else {
                Vec::new()
            };
            if let Some(manifest) = page {
                commands.extend(extension_commands(manifest));
            }
            if messaging {
                commands.push("sendMessage".to_string());
            }
            let origin = self.location.borrow().origin().to_owned();
            let capabilities = Capabilities::default().grant(Grant {
                windows: vec![id.to_string()],
                origins: vec![origin.clone()],
                commands,
            });
            self.set_host_bridge(
                HostBridge::new(router, capabilities, id),
                origin,
                self.socket_waker(),
            );
            if page.is_some() {
                self.install_extension_api(include_str!("extension_api.js"), true)?;
            }
            if storage {
                self.install_extension_api(include_str!("content_storage.js"), true)?;
            }
        }
        if page.is_none() {
            self.install_extension_api(include_str!("message_listener.js"), connected)?;
        }
        self.install_extension_api(include_str!("content_messaging.js"), connected && messaging)?;
        self.install_browser_namespace()
    }

    pub(super) fn install_browser_namespace(&mut self) -> Result<(), ScriptError> {
        self.execute("globalThis.browser = { ...chrome };")
    }

    pub(crate) fn install_extension_runtime(
        &mut self,
        id: &str,
        manifest: &serde_json::Value,
        messages: &BTreeMap<String, String>,
    ) -> Result<(), ScriptError> {
        let _heap = heap::enter(self.heap_id);
        let install = self.eval_script_value(include_str!("extension_runtime.js"))?;
        let catalog = if messages.is_empty() {
            Value::Undefined
        } else {
            Value::String(serde_json::to_string(messages).unwrap().into())
        };
        self.call(
            install,
            vec![
                Value::String(id.into()),
                Value::String(manifest.to_string().into()),
                catalog,
            ],
        )?;
        Ok(())
    }

    pub(crate) fn install_extension_api(
        &mut self,
        source: &str,
        connected: bool,
    ) -> Result<(), ScriptError> {
        let _heap = heap::enter(self.heap_id);
        let install = self.eval_script_value(source)?;
        let arguments = if connected {
            vec![
                Value::builtin(Builtin::CeriInvoke),
                Value::builtin(Builtin::CeriListen),
                Value::builtin(Builtin::CeriEmit),
            ]
        } else {
            Vec::new()
        };
        self.call(install, arguments)?;
        Ok(())
    }

    pub(crate) fn extension_resource(&self, address: &str) -> Option<crate::Resource> {
        if self.is_extension_page() {
            let url = self.location.borrow().resolve(address).ok()?;
            if url.origin() != self.location.borrow().origin() {
                return None;
            }
            return self.resource_provider.as_ref()?.provide(&url).ok()?;
        }
        self.content_provider.as_ref()?.resource(
            &self.location.borrow(),
            self.content_revision,
            address,
        )
    }

    pub(super) fn fetch_extension(
        &self,
        mut address: String,
        options: &FetchOptions,
    ) -> PromiseHandle {
        if (options.policy.mode == "same-origin"
            && !self.is_content_script
            && !self.is_extension_page())
            || (matches!(options.method.to_ascii_uppercase().as_str(), "GET" | "HEAD")
                && !options.body.is_empty())
        {
            return self.rejected_promise("Failed to fetch");
        }
        if let Some(fragment) = address.find('#') {
            address.truncate(fragment);
        }
        let Some(resource) = self.extension_resource(&address) else {
            return self.rejected_promise("Failed to fetch");
        };
        // chromium reads the same immutable file for every method, including head
        let (mime, mut bytes) = resource.into_parts();
        if let Some(value) = options.headers.get("range") {
            let Some(range) = file_range(value, bytes.len()) else {
                return self.rejected_promise("Failed to fetch");
            };
            bytes.copy_within(range.clone(), 0);
            bytes.truncate(range.len());
        }
        let integrity = &options.policy.integrity;
        if !integrity.is_empty() && !cors::integrity_holds(integrity, &bytes) {
            return self.rejected_promise("Failed to fetch");
        }
        let headers = BTreeMap::from([
            ("content-type".into(), mime.clone()),
            ("access-control-allow-origin".into(), "*".into()),
            ("cross-origin-resource-policy".into(), "cross-origin".into()),
            ("cache-control".into(), "no-cache".into()),
        ]);
        self.fulfilled_promise(Value::Response(Rc::new(response_data(
            address,
            200,
            "OK".into(),
            mime,
            headers_handle(headers, false),
            bytes,
            ResponseMetadata {
                redirected: false,
                response_type: "basic".to_string(),
            },
        ))))
    }

    pub(crate) fn install_content_scripts(
        &mut self,
        scripts: Vec<ContentScript>,
        provider: &dyn ContentScripts,
        make_world: impl Fn() -> Box<Self>,
    ) {
        let mut document_id = None;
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
                runtime.content_provider = self.content_provider.clone();
                runtime.content_revision = self.content_revision;
                runtime.begin_loading();
                let mut world = ContentWorld {
                    id: script.extension_id.clone(),
                    runtime,
                    events: None,
                    channel: None,
                };
                if let Err(error) = world
                    .runtime
                    .inherit_history(self)
                    .and_then(|_| {
                        world.runtime.install_extension_runtime(
                            &world.id,
                            &script.manifest,
                            &provider.messages(&world.id, self.content_revision),
                        )
                    })
                    .and_then(|_| {
                        world.install_apis(
                            provider,
                            self.content_revision,
                            document_id.get_or_insert_with(random_uuid),
                        )
                    })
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
        for index in 0..self.content_worlds.len() {
            let runtime = &mut self.content_worlds[index].runtime;
            if runtime.has_mutations() || runtime.mutation_records_waiting() {
                if let Err(error) = runtime.drain_microtasks() {
                    runtime.report(error.to_string());
                    runtime.stop_content_observers();
                }
                ran = true;
            }
            inserted.append(&mut runtime.content_insertions);
            self.take_content_navigation(index)?;
        }
        ran |= self.drain_content_images();
        self.run_element_reactions()?;
        for (node, source) in inserted {
            self.start_script(node, source);
            ran = true;
        }
        Ok(ran || self.has_mutations() || !self.microtasks.is_empty())
    }
}
