use super::*;
use crate::{Capabilities, ContentScript, ContentScripts, Grant, ScriptTiming};

pub(crate) fn new_document_id() -> String {
    let mut id = random_uuid().replace('-', "");
    id.make_ascii_uppercase();
    id
}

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

pub(super) fn packaged_response(
    address: String,
    resource: crate::Resource,
    range: Option<&str>,
    integrity: &str,
) -> Option<cors::Filtered> {
    let (mime, mut bytes) = resource.into_parts();
    if let Some(value) = range {
        let range = file_range(value, bytes.len())?;
        bytes.copy_within(range.clone(), 0);
        bytes.truncate(range.len());
    }
    if !integrity.is_empty() && !cors::integrity_holds(integrity, &bytes) {
        return None;
    }
    let headers = BTreeMap::from([
        ("content-type".into(), mime.clone()),
        ("access-control-allow-origin".into(), "*".into()),
        ("cross-origin-resource-policy".into(), "cross-origin".into()),
        ("cache-control".into(), "no-cache".into()),
    ]);
    Some(cors::Filtered {
        hidden: None,
        status_text: String::new(),
        url: address,
        status: 200,
        mime,
        headers,
        body: bytes,
        redirected: false,
        kind: "basic".into(),
    })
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

pub(super) const PORT_COMMANDS: [&str; 4] = [
    "port.connect",
    "port.post",
    "port.disconnect",
    "port.decline",
];

pub(super) fn extension_commands(manifest: &serde_json::Value) -> Vec<String> {
    let mut commands = vec![
        "network.fetch",
        "runtime.openOptionsPage",
        "runtime.sendMessageExternal",
        "runtime.setUninstallURL",
        "tabs.query",
        "windows.get",
        "windows.create",
        "windows.update",
        "windows.remove",
        "tabs.get",
        "tabs.getCurrent",
        "tabs.create",
        "tabs.update",
        "tabs.remove",
        "tabs.move",
        "tabs.reload",
        "tabs.sendMessage",
        "permissions.getAll",
        "permissions.contains",
        "permissions.request",
        "permissions.remove",
    ];
    let has = |permission: &str| {
        manifest["permissions"]
            .as_array()
            .is_some_and(|permissions| permissions.iter().any(|name| name == permission))
    };
    if has("contextMenus") {
        commands.extend([
            "contextMenus.create",
            "contextMenus.update",
            "contextMenus.remove",
            "contextMenus.removeAll",
        ]);
    }
    if has("alarms") {
        commands.extend([
            "alarms.create",
            "alarms.clear",
            "alarms.clearAll",
            "alarms.get",
            "alarms.getAll",
        ]);
    }
    if has("idle") {
        commands.extend(["idle.queryState", "idle.setDetectionInterval"]);
    }
    if has("privacy") {
        commands.push("privacy.keepsPasswords");
    }
    if has("declarativeNetRequest") || has("declarativeNetRequestWithHostAccess") {
        commands.extend([
            "declarativeNetRequest.getEnabledRulesets",
            "declarativeNetRequest.isRegexSupported",
            "declarativeNetRequest.getAvailableStaticRuleCount",
            "declarativeNetRequest.updateEnabledRulesets",
            "declarativeNetRequest.getDynamicRules",
            "declarativeNetRequest.getSessionRules",
            "declarativeNetRequest.updateDynamicRules",
            "declarativeNetRequest.updateSessionRules",
        ]);
    }
    if has("webNavigation") {
        commands.extend(["webNavigation.getAllFrames", "webNavigation.getFrame"]);
    }
    if manifest["manifest_version"] == 3 && has("scripting") {
        commands.extend([
            "scripting.executeScript",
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
            "action.setIcon",
            "action.setTitle",
            "action.getTitle",
            "action.setPopup",
            "action.getPopup",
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

type InjectionCallback = Box<dyn FnOnce(Result<String, String>)>;

#[derive(Clone, Copy)]
enum ClientSite<'a> {
    Top,
    Child(&'a AppUrl, &'a crate::ScriptFrame),
    Extension(&'a crate::ExtensionFrame),
}

pub(super) struct InjectionReply {
    frame_id: u32,
    document: String,
    callback: RefCell<Option<InjectionCallback>>,
}

impl InjectionReply {
    pub(super) fn finish(&self, runtime: &mut ScriptRuntime, value: Value) {
        let Some(reply) = self.callback.take() else {
            return;
        };
        let result = runtime.json_text(&value).unwrap_or_else(|_| {
            runtime.pending_exception.take();
            "null".into()
        });
        if result.len() > 1024 * 1024 {
            return reply(Err("Script result exceeds 1 MiB.".into()));
        }
        let document = &self.document;
        reply(Ok(format!(
            r#"{{"frameId":{},"documentId":"{document}","result":{result}}}"#,
            self.frame_id
        )));
    }
}

impl Drop for InjectionReply {
    fn drop(&mut self) {
        if let Some(reply) = self.callback.take() {
            reply(Err("The script no longer has a result.".into()));
        }
    }
}

impl ScriptRuntime {
    pub(super) fn set_content_active(&mut self, active: bool) {
        for connection in self.content_connections.values() {
            let mut batch = connection.events.lock().unwrap();
            batch.resting = !active;
            if !active {
                batch
                    .messages
                    .retain(|(name, _)| !matches!(*name, "message" | "port"));
                batch.bytes = batch
                    .messages
                    .iter()
                    .map(|(_, payload)| payload.len())
                    .sum();
            }
            drop(batch);
            if let Some(channel) = &connection.channel {
                channel.set_active(active);
            }
        }
        if !active {
            let realms = self.content_connections.keys().copied().collect::<Vec<_>>();
            for realm in realms {
                self.with_realm(realm, |runtime| {
                    if let Err(error) = runtime.dispatch_host_event("port", r#"{"reset":true}"#) {
                        runtime.report_exception(error);
                    }
                });
            }
        }
    }

    pub(super) fn pump_content_events(&mut self) -> Result<usize, ScriptError> {
        let ready = self
            .content_connections
            .iter()
            .filter_map(|(&realm, connection)| {
                let mut batch = connection.events.lock().unwrap();
                if batch.resting {
                    return None;
                }
                let bridge = if realm == 0 {
                    &self.bridge
                } else {
                    &connection.bridge
                };
                if batch.messages.is_empty()
                    && !batch.overflow
                    && (realm == self.active_realm || !bridge.as_ref().is_some_and(|b| b.pending()))
                {
                    return None;
                }
                Some((realm, std::mem::take(&mut *batch)))
            })
            .collect::<Vec<_>>();
        let mut count = 0;
        for (realm, batch) in ready {
            if self.content_connections.contains_key(&realm) {
                count += self.with_realm(realm, |rt| rt.dispatch_content_events(batch))?;
            }
        }
        Ok(count)
    }

    fn dispatch_content_events(&mut self, batch: ContentEvents) -> Result<usize, ScriptError> {
        if batch.overflow {
            self.report("Extension event queue full");
        }
        let mut processed = self.settle_command_replies()?;
        for (name, payload) in batch.messages {
            processed += self.dispatch_host_event(name, &payload)?;
        }
        Ok(processed)
    }

    pub(crate) fn install_frame_client(
        &mut self,
        provider: &dyn ContentScripts,
        frame: &crate::ExtensionFrame,
    ) -> Result<(), ScriptError> {
        self.install_content_client(
            frame.entry.host(),
            provider,
            frame.revision,
            &new_document_id(),
            ClientSite::Extension(frame),
            None,
        )
    }

    fn install_content_client(
        &mut self,
        id: &str,
        provider: &dyn ContentScripts,
        revision: u64,
        document_id: &str,
        site: ClientSite,
        child_world: Option<Rc<()>>,
    ) -> Result<(), ScriptError> {
        let queue = Arc::new(Mutex::new(ContentEvents::default()));
        let weak = Arc::downgrade(&queue);
        let wake = self.socket_waker();
        let enqueue = move |name: &'static str, payload: String| {
            let Some(queue) = weak.upgrade() else {
                return false;
            };
            let mut batch = queue.lock().unwrap();
            if batch.resting && matches!(name, "message" | "port") {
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
            message: Arc::new(move |payload| {
                if let Some(packet) = payload.get("port") {
                    enqueue("port", packet.to_string())
                } else {
                    enqueue("message", payload.to_string())
                }
            }),
        };
        let channel = match site {
            ClientSite::Extension(info) => provider.open_frame_channel(info, client),
            ClientSite::Child(top, frame) => {
                provider.open_child_channel(id, top, frame, revision, client)
            }
            ClientSite::Top => provider.open_channel(id, &self.location.borrow(), revision, client),
        };
        let router: Option<Rc<dyn crate::CommandRouter>> = match &channel {
            Some(channel) => Some(channel.clone()),
            None if matches!(site, ClientSite::Top) => {
                provider.storage(id, &self.location.borrow(), revision, changed)
            }
            None => None,
        };
        let storage = router.is_some() && provider.has_storage(id);
        self.content_connections.insert(
            self.active_realm,
            ContentConnection {
                _child_world: child_world,
                events: queue,
                channel,
                bridge: None,
            },
        );
        let result =
            self.install_extension_client(id, router, storage, provider.messaging(id), None);
        if result.is_err() {
            self.content_connections.remove(&self.active_realm);
        }
        result
    }

    pub(crate) fn install_extension_page(
        &mut self,
        id: &str,
        manifest: &serde_json::Value,
        messages: &BTreeMap<String, String>,
        router: Rc<dyn crate::CommandRouter>,
        tab_id: Option<u64>,
    ) -> Result<(), ScriptError> {
        let origin = format!("chrome-extension://{id}");
        if !self.is_extension() || self.location.borrow().origin() != origin {
            return Err(runtime_error("invalid extension page origin"));
        }
        self.install_extension_runtime(id, manifest, messages)?;
        let storage = manifest["permissions"]
            .as_array()
            .is_some_and(|permissions| permissions.iter().any(|name| name == "storage"));
        self.install_extension_client(id, Some(router), storage, true, Some((manifest, tab_id)))
    }

    fn install_extension_client(
        &mut self,
        id: &str,
        router: Option<Rc<dyn crate::CommandRouter>>,
        storage: bool,
        messaging: bool,
        page: Option<(&serde_json::Value, Option<u64>)>,
    ) -> Result<(), ScriptError> {
        let connected = router.is_some();
        if let Some(router) = router {
            let mut commands = if storage {
                storage_commands()
            } else {
                Vec::new()
            };
            if let Some((manifest, _)) = page {
                commands.extend(extension_commands(manifest));
            }
            commands.extend(PORT_COMMANDS.map(String::from));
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
            if let Some((_, tab_id)) = page {
                self.install_privileged_api(tab_id)?;
            }
            if storage {
                self.install_extension_api(include_str!("content_storage.js"), true)?;
            }
        }
        self.install_extension_api(include_str!("message_listener.js"), connected)?;
        self.install_extension_api(include_str!("content_messaging.js"), connected && messaging)?;
        self.install_extension_api(include_str!("ports.js"), connected)?;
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

    fn extension_bridge() -> Vec<Value> {
        vec![
            Value::builtin(Builtin::CeriInvoke),
            Value::builtin(Builtin::CeriListen),
            Value::builtin(Builtin::CeriEmit),
        ]
    }

    pub(super) fn install_privileged_api(
        &mut self,
        tab_id: Option<u64>,
    ) -> Result<(), ScriptError> {
        self.enable_extension_databases();
        let _heap = heap::enter(self.heap_id);
        let install = self.eval_script_value(include_str!("extension_api.js"))?;
        let os = match std::env::consts::OS {
            "windows" => "win",
            "macos" => "mac",
            other => other,
        };
        let arch = match std::env::consts::ARCH {
            "x86" => "x86-32",
            "x86_64" => "x86-64",
            "aarch64" => "arm64",
            other => other,
        };
        let mut arguments = Self::extension_bridge();
        arguments.push(Value::String(os.into()));
        arguments.push(Value::String(arch.into()));
        arguments.push(tab_id.map_or(Value::Undefined, |n| Value::Number(n as f64)));
        self.call(install, arguments)?;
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
            Self::extension_bridge()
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
        let range = options.headers.get("range").map(String::as_str);
        match packaged_response(address, resource, range, &options.policy.integrity) {
            Some(response) => self.fulfilled_promise(response.value(false)),
            None => self.rejected_promise("Failed to fetch"),
        }
    }

    fn new_content_world(&self, provider: &Arc<dyn ContentScripts>, revision: u64) -> Box<Self> {
        let mut world = Box::new(Self::with_resources_and_storage_and_runtime_info(
            self.document.clone(),
            self.resources
                .clone()
                .expect("a browser page has resources"),
            self.resource_provider.clone(),
            self.location.borrow().clone(),
            self.storage_handles.0.clone(),
            self.storage_handles.1.clone(),
            None,
        ));
        world.set_time_zone(self.time_zone.clone());
        world.set_locale(self.locale.clone());
        world.set_languages(&self.spoken);
        world.set_privacy_signal(self.privacy_signal);
        world.content_provider = Some(provider.clone());
        world.content_revision = revision;
        if self.web_mode {
            world.set_web_policy(self.policy.clone(), self.secure_context);
        }
        world.show_address();
        if let Some(inputs) = &self.layout_inputs {
            world.set_layout_inputs(inputs.clone());
        }
        world.set_socket_waker(self.socket_waker());
        world.set_viewport_metrics(self.viewport);
        world.set_frame_interval(self.frame_interval);
        world.start_hidden(!self.visible);
        world.start_focused(self.window_focused);
        world.withhold_clipboard();
        if self.page_time.live {
            world.follow_real_time();
        }
        world
    }

    fn attach_content_world(
        &mut self,
        id: &str,
        manifest: &serde_json::Value,
        owner: Option<NodeId>,
        document: &str,
        site: ClientSite<'_>,
        (provider, revision): (&Arc<dyn ContentScripts>, u64),
    ) -> Result<(), ScriptError> {
        let world = self.content_worlds.iter().find(|world| world.id == id);
        if let Some(world) = world {
            let realm = match owner {
                Some(owner) => world
                    .runtime
                    .frame_windows
                    .get(&owner)
                    .and_then(|frame| frame.realm),
                None => Some(0),
            };
            if realm.is_some_and(|realm| world.runtime.content_connections.contains_key(&realm)) {
                return Ok(());
            }
        }
        let child_world =
            if matches!(site, ClientSite::Child(..)) {
                Some(self.reserve_child_world().ok_or_else(|| {
                    runtime_error("Too many isolated extension frames in this tab.")
                })?)
            } else {
                None
            };
        if world.is_none() {
            let mut runtime = self.new_content_world(provider, revision);
            runtime.is_content_script = true;
            runtime.user_agent = self.user_agent.clone();
            runtime.content_parent = Rc::downgrade(&self.link);
            runtime.begin_loading();
            runtime.inherit_history(self)?;
            self.content_worlds.push(ContentWorld {
                id: id.into(),
                runtime,
            });
        }
        let (target, realm) = self.script_target(id, owner, false)?;
        let _heap = heap::enter(target.heap_id);
        target.with_realm(realm, |rt| {
            rt.install_extension_runtime(id, manifest, &provider.messages(id, revision))?;
            rt.install_content_client(id, provider.as_ref(), revision, document, site, child_world)
        })
    }

    fn script_target(
        &mut self,
        extension: &str,
        owner: Option<NodeId>,
        main_world: bool,
    ) -> Result<(&mut Self, u16), ScriptError> {
        let target = if main_world {
            &mut *self
        } else {
            let world = self
                .content_worlds
                .iter_mut()
                .find(|world| world.id == extension)
                .ok_or_else(|| runtime_error("No isolated world for this extension."))?;
            world.runtime.ready_state.set(self.ready_state.get());
            if let Some(owner) = owner {
                world
                    .runtime
                    .mirror_script_frame(&self.frame_windows, owner)?;
            }
            &mut *world.runtime
        };
        let _heap = heap::enter(target.heap_id);
        let realm = match owner {
            Some(owner) => target
                .frame_realm(owner)
                .ok_or_else(|| runtime_error("The target document is no longer active."))?,
            None => 0,
        };
        Ok((target, realm))
    }

    pub(crate) fn inject_script(
        &mut self,
        injection: &crate::ScriptInjection,
        frame: &crate::ScriptFrame,
        provider: &Arc<dyn ContentScripts>,
        manifest: &serde_json::Value,
        reply: InjectionCallback,
    ) {
        let _heap = heap::enter(self.heap_id);
        let extension = &injection.extension_id;
        let owner = self.script_frame_owner(frame);
        if !injection.main_world {
            let Ok(top) = AppUrl::parse_web(&injection.url) else {
                return reply(Err("The tab has no active document.".into()));
            };
            let site = if frame.frame_id == 0 {
                ClientSite::Top
            } else {
                ClientSite::Child(&top, frame)
            };
            if let Err(error) = self.attach_content_world(
                extension,
                manifest,
                owner,
                &frame.document_id,
                site,
                (provider, injection.revision),
            ) {
                return reply(Err(error.to_string()));
            }
        }
        let (target, realm) = match self.script_target(extension, owner, injection.main_world) {
            Ok(result) => result,
            Err(error) => return reply(Err(error.to_string())),
        };
        let _world_heap = heap::enter(target.heap_id);
        let reply = Rc::new(InjectionReply {
            frame_id: frame.frame_id,
            document: frame.document_id.clone(),
            callback: RefCell::new(Some(reply)),
        });
        let result = target.with_realm(realm, |rt| rt.run_injection(&injection.js, reply));
        drop(_world_heap);
        if let Err(error) = result {
            self.report(format!("Extension {extension}: {error}"));
        }
        if !injection.main_world
            && let Err(error) = self.drain_microtasks()
        {
            self.report(error.to_string());
        }
    }

    fn run_injection(
        &mut self,
        sources: &[String],
        reply: Rc<InjectionReply>,
    ) -> Result<(), ScriptError> {
        let _heap = heap::enter(self.heap_id);
        let Some((last, files)) = sources.split_last() else {
            return Err(runtime_error("No scripts to run"));
        };
        for source in files {
            self.execute_reporting(source)?;
        }
        let result = self.eval_script_value(last);
        self.clear_script_origin();
        match result {
            Ok(Value::Promise(promise)) => {
                let on_settle = |rejected| {
                    self.native_function(
                        Native::Promise(Rc::new(promises::PromiseFunction::Injection(
                            reply.clone(),
                            rejected,
                        ))),
                        "",
                        1,
                    )
                };
                self.promise_then(promise, Some(&on_settle(false)), Some(&on_settle(true)))?;
            }
            Ok(value) => reply.finish(self, value),
            Err(error) => {
                self.report_exception(error);
                reply.finish(self, Value::Null);
            }
        }
        self.drain_microtasks()?;
        self.pump_workers().map(|_| ())
    }

    pub(crate) fn install_content_scripts(&mut self, scripts: Vec<ContentScript>) {
        let frame = self
            .navigation_watch
            .as_ref()
            .and_then(|watch| watch.loading_child());
        self.content_scripts = self.prepare_content_scripts(scripts, None, frame.as_ref());
    }

    fn prepare_content_scripts(
        &mut self,
        mut scripts: Vec<ContentScript>,
        local: Option<(NodeId, NodeId, u32)>,
        frame: Option<&crate::ScriptFrame>,
    ) -> Vec<ContentScript> {
        let Some(provider) = self.content_provider.clone().or_else(|| {
            self.navigation_watch
                .as_ref()
                .map(|watch| watch.provider.clone())
        }) else {
            return Vec::new();
        };
        let top;
        let (document, site) = if let Some(frame) = frame {
            let Some(url) = self.link.top().page() else {
                return Vec::new();
            };
            top = url;
            (frame.document_id.clone(), ClientSite::Child(&top, frame))
        } else {
            (
                self.content_document_id
                    .get_or_insert_with(new_document_id)
                    .clone(),
                ClientSite::Top,
            )
        };
        scripts.retain(|script| {
            if script.js.is_empty() {
                return false;
            }
            if !script.main_world
                && let Err(error) = self.attach_content_world(
                    &script.extension_id,
                    &script.manifest,
                    local.map(|(owner, _, _)| owner),
                    &document,
                    site,
                    (&provider, self.content_revision),
                )
            {
                self.report(format!(
                    "Could not initialize extension {}: {error}",
                    script.extension_id
                ));
                return false;
            }
            true
        });
        if scripts
            .iter()
            .any(|entry| entry.timing == ScriptTiming::Start)
        {
            self.hold_for_content_start(local.map(|(_, root, _)| root));
            self.run_document_scripts(
                &mut scripts,
                local.map(|(owner, _, id)| (owner, id)),
                ScriptTiming::Start,
            );
            self.parse_on();
        }
        scripts
    }

    fn hold_for_content_start(&mut self, root: Option<NodeId>) {
        let mut held = Vec::new();
        let mut document = self.document.borrow_mut();
        let html = match root {
            Some(root) => document.document_element_of(root),
            None => document.document_element(),
        };
        if let Some(html) = html {
            self.retained_orphans.extend(document.take_orphans());
            for child in document.children(html).to_vec() {
                document.remove(child);
                held.push((html, child));
            }
            document.take_orphans();
        }
        self.unparsed.push(held);
    }

    pub(super) fn install_child_scripts(
        &mut self,
        owner: NodeId,
        root: NodeId,
        id: u32,
        frame: crate::ScriptFrame,
        site: AppUrl,
    ) -> Vec<ContentScript> {
        let (Some(watch), Some(top)) = (&self.navigation_watch, self.link.top().page()) else {
            return Vec::new();
        };
        let mut scripts = watch
            .provider
            .for_child(&top, &site, &frame.url, self.content_revision);
        if scripts.is_empty() {
            return scripts;
        }
        if crate::navigation::apply_content_css(&mut self.document.borrow_mut(), root, &mut scripts)
        {
            self.frame_windows[&owner].view.take();
        }
        self.prepare_content_scripts(scripts, Some((owner, root, id)), Some(&frame))
    }

    pub(crate) fn run_content_scripts(&mut self, timing: ScriptTiming) {
        let mut scripts = std::mem::take(&mut self.content_scripts);
        self.run_document_scripts(&mut scripts, None, timing);
        self.content_scripts = scripts;
    }

    pub(super) fn run_document_scripts(
        &mut self,
        scripts: &mut Vec<ContentScript>,
        frame: Option<(NodeId, u32)>,
        timing: ScriptTiming,
    ) {
        for script in std::mem::take(scripts) {
            if script.timing != timing {
                scripts.push(script);
                continue;
            }
            for js in script.js {
                if let Some((owner, id)) = frame
                    && !self.live_frame_target(owner, id)
                {
                    return;
                }
                let result = self
                    .script_target(
                        &script.extension_id,
                        frame.map(|(owner, _)| owner),
                        script.main_world,
                    )
                    .and_then(|(target, realm)| {
                        let _heap = heap::enter(target.heap_id);
                        target.with_realm(realm, |rt| rt.execute_reporting(&js))
                    });
                if let Err(error) = result {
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
        self.observers.clear();
        self.observers_turn = None;
        self.slots = Default::default();
        self.report("Extension observer delivery limit exceeded");
    }

    pub(super) fn drain_content_scripts(&mut self) -> Result<bool, ScriptError> {
        let mut ran = false;
        let mut inserted = Vec::new();
        let mut frames = Vec::new();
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
            frames.append(&mut runtime.content_frames);
            self.take_content_navigation(index)?;
        }
        if !frames.is_empty() {
            self.load_content_frames(frames)?;
            ran = true;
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
