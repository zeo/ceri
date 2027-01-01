use ceri_engine::{CommandCall, CommandReply, CommandRouter, ExtensionWorker, ScriptError};
use serde_json::{Value, json};
use std::cell::{Cell, RefCell};
use std::rc::Rc;
use std::time::{Duration, Instant};

const ID: &str = "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa";

fn registered_commands() -> Value {
    json!([
        {"name": "toggle-hub", "description": "Toggle Hub", "shortcut": "Ctrl+Shift+H"},
        {"name": "focus-search", "shortcut": ""}
    ])
}

#[derive(Default)]
struct Host {
    responses: RefCell<Vec<Value>>,
    subscriptions: RefCell<Vec<bool>>,
    read: RefCell<Option<CommandReply>>,
    ports: RefCell<Vec<Value>>,
    broadcasts: RefCell<Vec<String>>,
    opening: RefCell<Option<CommandReply>>,
    command_reads: Cell<usize>,
    tab_events: RefCell<Vec<Value>>,
    reloads: RefCell<Vec<Value>>,
    actions: RefCell<Vec<Value>>,
}

impl CommandRouter for Host {
    fn invoke(&self, call: CommandCall, reply: CommandReply) {
        assert_eq!(call.window, ID);
        assert_eq!(call.origin, format!("chrome-extension://{ID}"));
        match call.command.as_str() {
            "port.broadcast" => {
                self.broadcasts.borrow_mut().push(call.payload);
                reply.send(Ok("null".into()));
            }
            "port.connect" | "port.post" | "port.disconnect" | "port.decline" => {
                let payload: Value = serde_json::from_str(&call.payload).unwrap();
                self.ports.borrow_mut().push(json!([call.command, payload]));
                if call.command == "port.connect" {
                    assert!(self.opening.replace(Some(reply)).is_none());
                } else if call.command == "port.post" && payload["message"] == "busy" {
                    reply.send(Err("queue full".into()));
                } else {
                    reply.send(Ok("null".into()));
                }
            }
            "get" => {
                assert_eq!(call.payload, r#""theme""#);
                assert!(self.read.replace(Some(reply)).is_none());
            }
            "sync.get" => {
                assert_eq!(call.payload, r#""theme""#);
                reply.send(Ok(r#"{"theme":"amber"}"#.into()));
            }
            "declarativeNetRequest.getEnabledRulesets" => {
                assert_eq!(call.payload, "null");
                reply.send(Ok(r#"["base"]"#.into()));
            }
            "declarativeNetRequest.updateEnabledRulesets" => {
                let args: Value = serde_json::from_str(&call.payload).unwrap();
                assert_eq!(args, json!({"enableRulesetIds":["reading"]}));
                reply.send(Ok("null".into()));
            }
            "declarativeNetRequest.isRegexSupported" => {
                let args: Value = serde_json::from_str(&call.payload).unwrap();
                assert_eq!(args, json!({"regex":"ad[0-9]","isCaseSensitive":true}));
                reply.send(Ok(r#"{"isSupported":true}"#.into()));
            }
            "declarativeNetRequest.getAvailableStaticRuleCount" => {
                assert_eq!(call.payload, "null");
                reply.send(Ok("29700".into()));
            }
            "declarativeNetRequest.getDynamicRules" => {
                assert_eq!(call.payload, "{}");
                reply.send(Ok("[]".into()));
            }
            "declarativeNetRequest.getSessionRules" => {
                assert_eq!(call.payload, r#"{"ruleIds":[8]}"#);
                reply.send(Ok(r#"[{"id":8}]"#.into()));
            }
            "declarativeNetRequest.updateSessionRules" => {
                assert_eq!(call.payload, r#"{"removeRuleIds":[8]}"#);
                reply.send(Ok("null".into()));
            }
            "declarativeNetRequest.updateDynamicRules" => {
                assert_eq!(call.payload, r#"{"removeRuleIds":[9]}"#);
                reply.send(Err("Update denied".into()));
            }
            "windows.get" => {
                let info: Value = serde_json::from_str(&call.payload).unwrap();
                let mut window = json!({"id":1,"type":"normal","focused":true});
                if info["populate"] == true {
                    window["tabs"] = json!([{"id":13}]);
                }
                if info["id"] == 2 {
                    reply.send(Err("No window with id: 2.".into()));
                } else if info["all"] == true {
                    reply.send(Ok(if info["normal"] == true {
                        json!([window])
                    } else {
                        json!([])
                    }
                    .to_string()));
                } else {
                    reply.send(Ok(window.to_string()));
                }
            }
            "runtime.openOptionsPage" => {
                assert_eq!(call.payload, "null");
                reply.send(Ok("null".into()));
            }
            "runtime.setUninstallURL" => {
                let url: String = serde_json::from_str(&call.payload).unwrap();
                match url.as_str() {
                    "" | "https://example.test/bye" => reply.send(Ok("null".into())),
                    "file:///local" => reply.send(Err("Invalid URL".into())),
                    _ => panic!("unexpected uninstall URL {url}"),
                }
            }
            "scripting.executeScript" => {
                let options: Value = serde_json::from_str(&call.payload).unwrap();
                if options["target"]["tabId"] == 2 {
                    assert_eq!(
                        options,
                        json!({"target":{"tabId":2,"allFrames":true}, "files":["script.js"]})
                    );
                    reply.send(Err("Access denied".into()));
                } else {
                    assert_eq!(
                        options,
                        json!({
                            "target":{"tabId":1,"frameIds":[0]}, "world":"MAIN",
                            "func":"async (n, opts) => n + opts.x", "args":[3,{"x":5}], "injectImmediately":true
                        })
                    );
                    reply.send(Ok(r#"[{"result":8,"frameId":0,"documentId":"doc"}]"#.into()));
                }
            }
            "scripting.registerContentScripts" => {
                let scripts: Value = serde_json::from_str(&call.payload).unwrap();
                assert_eq!(
                    scripts,
                    json!([{"id":"menu", "matches":["https://site.test/*"], "js":["menu.js"],
                            "css":["style.css"], "runAt":"document_start", "allFrames":true,
                            "matchOriginAsFallback":true, "persistAcrossSessions":false,
                            "excludeMatches":["https://site.test/skip"], "world":"MAIN"}])
                );
                reply.send(Ok("null".into()));
            }
            "scripting.getRegisteredContentScripts" => {
                assert_eq!(call.payload, "{}");
                reply.send(Ok(json!([{"id":"menu"}]).to_string()));
            }
            "scripting.updateContentScripts" => {
                assert_eq!(
                    serde_json::from_str::<Value>(&call.payload).unwrap(),
                    json!([{"id":"menu","world":"ISOLATED"}])
                );
                reply.send(Ok("null".into()));
            }
            "scripting.unregisterContentScripts" => {
                if call.payload == "{}" {
                    reply.send(Ok("null".into()));
                } else {
                    assert_eq!(call.payload, r#"{"ids":["missing"]}"#);
                    reply.send(Err("Unknown script".into()));
                }
            }
            "sendMessage" => {
                let message: Value = serde_json::from_str(&call.payload).unwrap();
                if message == "missing" {
                    reply.send(Err("No extension page".into()));
                } else {
                    reply.send(Ok(json!({"value":{"received":message}}).to_string()));
                }
            }
            "runtime.sendMessageExternal" => {
                let args: Value = serde_json::from_str(&call.payload).unwrap();
                if args["target"] == "cccccccccccccccccccccccccccccccc" {
                    reply.send(Ok(json!({"value":args["message"]}).to_string()));
                } else {
                    reply.send(Err(
                        "Could not establish connection. Receiving end does not exist.".into(),
                    ));
                }
            }
            "tabs.sendMessage" => {
                let args: Value = serde_json::from_str(&call.payload).unwrap();
                if args["tabId"] == 99 {
                    reply.send(Err("No receiver".into()));
                } else {
                    let result = match &args["message"] {
                        Value::Object(_) => json!({"value":args}),
                        Value::String(s) if s == "none" => json!({}),
                        value => json!({"value":value}),
                    };
                    reply.send(Ok(result.to_string()));
                }
            }
            "tabs.create" | "tabs.update" => {
                let args: Value = serde_json::from_str(&call.payload).unwrap();
                if args["tabId"] == 404 {
                    reply.send(Err("Unknown tab".into()));
                } else {
                    reply.send(Ok(call.payload));
                }
            }
            "tabs.remove" => {
                assert_eq!(call.payload, "[7,23]");
                reply.send(Ok("null".into()));
            }
            "tabs.reload" => {
                let args: Value = serde_json::from_str(&call.payload).unwrap();
                self.reloads.borrow_mut().push(args.clone());
                if args["tabId"] == 404 {
                    reply.send(Err("Unknown tab".into()));
                } else {
                    reply.send(Ok("null".into()));
                }
            }
            "tabs.query" => {
                let query: Value = serde_json::from_str(&call.payload).unwrap();
                assert_eq!(
                    query,
                    json!({"active": true, "currentWindow": true, "url": ["https://site.test/*"]})
                );
                reply.send(Ok(json!([{"id": 23}]).to_string()));
            }
            "tabs.get" => match call.payload.as_str() {
                "23" => reply.send(Ok(json!({"id": 23}).to_string())),
                "404" => reply.send(Err("Unknown tab".into())),
                payload => panic!("unexpected tab id {payload}"),
            },
            "tabs.getCurrent" => {
                assert_eq!(call.payload, "null");
                reply.send(Ok("null".into()));
            }
            "privacy.keepsPasswords" => {
                assert_eq!(call.payload, "null");
                reply.send(Ok("true".into()));
            }
            "permissions.getAll" => {
                assert_eq!(call.payload, "null");
                reply.send(Ok(
                    json!({"origins": ["https://example.org/*"], "permissions": []}).to_string(),
                ));
            }
            "permissions.contains" | "permissions.remove" | "permissions.request" => {
                let details: Value = serde_json::from_str(&call.payload).unwrap();
                assert_eq!(details, json!({"origins": ["https://example.org/*"]}));
                if call.command == "permissions.request" {
                    reply.send(Err("User gesture required".into()));
                } else {
                    reply.send(Ok("true".into()));
                }
            }
            "alarms.create" => {
                let args: Value = serde_json::from_str(&call.payload).unwrap();
                if args["info"] == json!({}) {
                    reply.send(Err("Missing time".into()));
                } else {
                    assert_eq!(
                        args,
                        json!({"name":"reload","info":{"delayInMinutes":2,"persistAcrossSessions":false}})
                    );
                    reply.send(Ok("null".into()));
                }
            }
            "alarms.get" => {
                assert_eq!(call.payload, r#""""#);
                reply.send(Ok("null".into()));
            }
            "alarms.clear" => {
                assert_eq!(call.payload, r#""reload""#);
                reply.send(Ok("true".into()));
            }
            "commands.getAll" => {
                assert_eq!(call.payload, "null");
                self.command_reads.set(self.command_reads.get() + 1);
                reply.send(Ok(registered_commands().to_string()));
            }
            name if name.starts_with("action.") => {
                let details: Value = serde_json::from_str(&call.payload).unwrap();
                self.actions.borrow_mut().push(json!([name, details]));
                if details["tabId"] == 404 {
                    reply.send(Err("Unknown tab".into()));
                    return;
                }
                let result = match name {
                    "action.getBadgeText" => json!("OFF"),
                    "action.getTitle" => json!("Hub"),
                    "action.getPopup" => {
                        json!("chrome-extension://aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa/panel.html")
                    }
                    "action.getBadgeBackgroundColor" => json!([0, 0, 255, 255]),
                    "action.getBadgeTextColor" => json!([255, 255, 255, 255]),
                    "action.isEnabled" => json!(false),
                    "action.getUserSettings" => json!({"isOnToolbar":false}),
                    _ => Value::Null,
                };
                reply.send(Ok(result.to_string()));
            }
            name => panic!("unexpected worker command {name}"),
        }
    }

    fn event(&self, window: &str, name: &str, payload: &str) {
        assert_eq!(window, ID);
        match name {
            "response" => self
                .responses
                .borrow_mut()
                .push(serde_json::from_str(payload).unwrap()),
            "tabs.watch" => self
                .tab_events
                .borrow_mut()
                .push(serde_json::from_str(payload).unwrap()),
            "changed" => self
                .subscriptions
                .borrow_mut()
                .push(serde_json::from_str(payload).unwrap()),
            _ => panic!("unexpected worker event {name}"),
        }
    }
}

fn start(
    files: &[(&str, &str)],
    module: bool,
    mut manifest: Value,
) -> Result<(ExtensionWorker, Rc<Host>), ScriptError> {
    let entry = files[0].0;
    manifest["manifest_version"] = json!(3);
    manifest["name"] = json!("Colors");
    manifest["version"] = json!("2");
    manifest["background"] = json!({"service_worker": entry});
    if module {
        manifest["background"]["type"] = json!("module");
    }
    let sources = files
        .iter()
        .map(|(name, code)| (name.to_string(), code.to_string()))
        .collect();
    let host = Rc::new(Host::default());
    let worker = ExtensionWorker::new(ID, &manifest, entry, module, sources, host.clone())?;
    Ok((worker, host))
}

fn classic(code: &str) -> (ExtensionWorker, Rc<Host>) {
    start(&[("worker.js", code)], false, json!({})).unwrap()
}

fn message(worker: &mut ExtensionWorker, id: u64, message: &str) {
    let request = json!({"id": id, "message": message, "sender": {"id": ID, "tab": {"id": 13}}});
    worker.dispatch("message", &request.to_string()).unwrap();
    worker.pump().unwrap();
}

#[test]
fn workers_send_to_other_extension_contexts_and_reject_unavailable_destinations() {
    let (mut worker, host) = classic(
        r#"
        chrome.runtime.onMessage.addListener(async () => {
            const id = chrome.runtime.id;
            const own = await chrome.runtime.sendMessage({open: true});
            const explicit = await browser.runtime.sendMessage(id, "panel", {});
            const error = await new Promise(resolve => chrome.runtime.sendMessage("missing",
                () => resolve(chrome.runtime.lastError.message)));
            const other = await chrome.runtime.sendMessage("bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb", "outside")
                .then(() => false, e => e.message.includes("Receiving end does not exist"));
            return [own.received, explicit.received, error, other, chrome.runtime.lastError === undefined];
        });
    "#,
    );
    message(&mut worker, 1, "go");
    for _ in 0..8 {
        if !host.responses.borrow().is_empty() {
            break;
        }
        worker.pump().unwrap();
    }
    assert_eq!(
        host.responses.take(),
        [json!({"id":1,"value":[{"open":true},"panel","No extension page",true,true]})]
    );
}

#[test]
fn workers_keep_external_message_listeners_separate_from_local_ones() {
    let (mut worker, host) = classic(
        r#"
        const outside=chrome.runtime.onMessageExternal;
        const listener=async (value,sender)=>{
            outside.removeListener(listener);
            const reply=await chrome.runtime.sendMessage(sender.id,{count:value+1});
            return [reply.count,outside.hasListeners(),chrome.runtime.onMessage.hasListeners()];
        };
        outside.addListener(listener);
        browser.runtime.onMessage.addListener((_,sender,respond)=>respond(outside.hasListener(listener)));
    "#,
    );
    let send = |w: &mut ExtensionWorker, id| {
        let packet = json!({"id":id,"sender":{"id":"c".repeat(32)},"message":6});
        w.dispatch("message", &packet.to_string()).unwrap();
        for _ in 0..8 {
            w.pump().unwrap();
        }
    };
    message(&mut worker, 1, "internal");
    send(&mut worker, 2);
    send(&mut worker, 3);
    message(&mut worker, 4, "after");
    assert_eq!(
        host.responses.take(),
        [
            json!({"id":1,"value":true}),
            json!({"id":2,"value":[7,false,true]}),
            json!({"id":3,"error":"Could not establish connection. Receiving end does not exist."}),
            json!({"id":4,"value":false}),
        ]
    );
}

#[test]
fn worker_lifecycle_reports_versions_and_canceled_suspends() {
    let (mut worker, host) = classic(
        r#"
        const log = [];
        const record = info => log.push(info.version);
        browser.runtime.onUpdateAvailable.addListener(record);
        chrome.runtime.onSuspend.addListener(() => {
            log.push("sleep");
            chrome.runtime.onUpdateAvailable.removeListener(record);
        });
        chrome.runtime.onSuspendCanceled.addListener(() => log.push("wake"));
        chrome.runtime.onMessage.addListener((_,sender,respond) => respond(log));
    "#,
    );
    worker
        .dispatch("updateAvailable", r#"{"version":"3.1"}"#)
        .unwrap();
    worker.dispatch("suspend", "null").unwrap();
    worker.dispatch("suspendCanceled", "null").unwrap();
    worker
        .dispatch("updateAvailable", r#"{"version":"4"}"#)
        .unwrap();
    message(&mut worker, 1, "state");
    assert_eq!(
        host.responses.take(),
        [json!({"id":1,"value":["3.1","sleep","wake"]})]
    );
}

#[test]
fn extension_windows_report_focus_and_bounds_and_support_populated_reads() {
    let (mut worker, host) = classic(
        r#"
        const api=browser.windows;
        const log=[];
        const remove= id => log.push("closed"+id);
        api.onFocusChanged.addListener(id=>log.push(id));
        api.onRemoved.addListener(remove);
        api.onRemoved.addListener(()=>log.push("popup"), {windowTypes:["popup"]});
        api.onCreated.addListener(window=>log.push(window.type));
        api.onBoundsChanged.addListener(window=>log.push(window.width));
        chrome.runtime.onMessage.addListener(async () => {
            const here=await api.getCurrent({populate:true});
            const all=await api.getAll({windowTypes:["popup"]});
            const last=await api.getLastFocused();
            const one=await api.get(api.WINDOW_ID_CURRENT);
            const missing=await new Promise(resolve=>api.get(2,
                () => resolve(chrome.runtime.lastError.message)));
            return [log,here.tabs[0].id,all,last.focused,one.id,missing,api.WINDOW_ID_NONE];
        });
    "#,
    );
    for payload in [
        json!(["onCreated",{"id":1,"type":"normal"},"normal"]),
        json!(["onBoundsChanged",{"id":1,"width":916},"normal"]),
        json!(["onFocusChanged", -1, "normal"]),
        json!(["onFocusChanged", 1, "normal"]),
        json!(["onRemoved", 1, "normal"]),
        json!(["onRemoved", 5, "popup"]),
    ] {
        worker.dispatch("windows", &payload.to_string()).unwrap();
    }
    message(&mut worker, 1, "state");
    for _ in 0..10 {
        if !host.responses.borrow().is_empty() {
            break;
        }
        worker.pump().unwrap();
    }
    assert_eq!(
        host.responses.take(),
        [
            json!({"id":1,"value":[["normal",916,-1,1,"closed1","closed5","popup"],13,[],true,1,"No window with id: 2.",-1]})
        ]
    );
    assert!(
        host.tab_events
            .borrow()
            .iter()
            .all(|events| *events == json!(["windows"]))
    );
}

#[test]
fn web_requests_only_notify_matching_listeners_with_their_requested_fields() {
    let source = r#"
        const api=browser.webRequest;
        const log=[];
        if (api) {
            const event=api.onCompleted;
            const onAll=info=>log.push([info.tabId,typeof info.responseHeaders]);
            event.addListener(onAll,{urls:["<all_urls>"]});
            const specific = {urls:["*://*.media.test/img/*/icon*size=2"],tabId:12,windowId:1,types:["image"]};
            event.addListener(info=>log.push(info.responseHeaders[0].value),specific,
                [api.OnCompletedOptions.RESPONSE_HEADERS]);
            specific.types.length=0;
            event.addListener(info=>log.push("wrong host"),{urls:["https://notmedia.test/*"]});
            for(const bad of [{urls:[12]},{tabs:[],urls:["<all_urls>"]},{types:["unknown"],urls:["*://*/*"]}]) {
                try {event.addListener(()=>{},bad);} catch(e) {log.push("bad");}
            }
            try { api.onBeforeRequest.addListener(()=>{}, {urls:["<all_urls>"]},["blocking"]); }
            catch(e) {log.push("readonly");}
            api.onErrorOccurred.addListener(onAll,{urls:["https://*.media.test/*"]});
            api.onErrorOccurred.removeListener(onAll);
        }
        chrome.runtime.onMessage.addListener(async () => api ? log : typeof chrome.webRequest);
    "#;
    for allowed in [false, true] {
        let permissions = if allowed {
            json!(["webRequest"])
        } else {
            json!(["declarativeNetRequest"])
        };
        let (mut worker, host) = start(
            &[("worker.js", source)],
            false,
            json!({"permissions":permissions}),
        )
        .unwrap();
        for (tab, url) in [
            (12, "https://media.test/img/0/icon?size=2"),
            (12, "http://cdn.media.test/img/1/icon?size=2"),
            (8, "https://media.test/img/1/icon?size=2"),
            (12, "https://other.test/img/1/icon?size=2"),
            (12, "https://media.test/img/1/icon?size=3"),
        ] {
            let payload = json!(["onCompleted",{"url":url,"type":"image","tabId":tab,"responseHeaders":[{"name":"content-type","value":"image/png"}]}]);
            worker.dispatch("webRequest", &payload.to_string()).unwrap();
        }
        message(&mut worker, 1, "log");
        let value = if allowed {
            assert_eq!(
                host.tab_events.take(),
                [
                    json!(["onCompleted"]),
                    json!(["onCompleted", "onErrorOccurred"]),
                    json!(["onCompleted"])
                ]
            );
            json!([
                "bad",
                "bad",
                "bad",
                "readonly",
                [12, "undefined"],
                "image/png",
                [12, "undefined"],
                "image/png",
                [8, "undefined"],
                [12, "undefined"],
                [12, "undefined"]
            ])
        } else {
            assert!(host.tab_events.take().is_empty());
            json!("undefined")
        };
        assert_eq!(host.responses.take(), [json!({"id":1,"value":value})]);
    }
}

#[test]
fn network_rule_commands_require_permission_and_support_callbacks_and_promises() {
    let code = r#"
        chrome.runtime.onMessage.addListener(async () => {
            const api = browser.declarativeNetRequest;
            if (!api) return typeof chrome.declarativeNetRequest;
            const allowed = await new Promise(resolve => api.isRegexSupported({regex:"ad[0-9]",isCaseSensitive:true}, resolve));
            const sets = await api.getEnabledRulesets();
            const available = await new Promise(resolve => api.getAvailableStaticRuleCount(resolve));
            const changed = await api.updateEnabledRulesets({enableRulesetIds:["reading"]});
            const rules = await api.getDynamicRules();
            const selected = await new Promise(resolve => api.getSessionRules({ruleIds:[8]}, resolve));
            const done = await api.updateSessionRules({removeRuleIds:[8]});
            const error = await new Promise(resolve => api.updateDynamicRules({removeRuleIds:[9]},
                () => resolve(chrome.runtime.lastError.message)));
            return [api.MAX_NUMBER_OF_REGEX_RULES, allowed.isSupported, sets, available, changed === undefined, rules, selected, done === undefined, error, !chrome.runtime.lastError];
        });
    "#;
    for permissions in [
        json!([]),
        json!(["declarativeNetRequestFeedback"]),
        json!(["declarativeNetRequest"]),
        json!(["declarativeNetRequestWithHostAccess"]),
    ] {
        let (mut worker, host) = start(
            &[("worker.js", code)],
            false,
            json!({"permissions":permissions}),
        )
        .unwrap();
        message(&mut worker, 1, "rules");
        for _ in 0..12 {
            if !host.responses.borrow().is_empty() {
                break;
            }
            worker.pump().unwrap();
        }
        let value = if matches!(
            permissions[0].as_str(),
            Some("declarativeNetRequest" | "declarativeNetRequestWithHostAccess")
        ) {
            json!([1000,true,["base"],29700,true,[],[{"id":8}],true,"Update denied",true])
        } else {
            json!("undefined")
        };
        assert_eq!(host.responses.take(), [json!({"id":1,"value":value})]);
    }
}

#[test]
fn port_messages_wait_for_open_and_cannot_follow_a_context_reset() {
    for reset in [false, true] {
        let (mut worker, host) = classic(
            r#"
                const channel = chrome.runtime.connect({name:"topic"});
                const payload = {a:1};
                channel.postMessage(payload);
                payload.a++;
                channel.disconnect();
                channel.disconnect();
            "#,
        );
        assert_eq!(
            host.ports.take(),
            [json!(["port.connect", {"id":1, "name":"topic"}])]
        );
        if reset {
            worker.dispatch("port", r#"{"reset":true}"#).unwrap();
        }
        host.opening.take().unwrap().send(Ok("null".into()));
        worker.pump().unwrap();
        if reset {
            assert!(host.ports.borrow().is_empty());
        } else {
            assert_eq!(
                host.ports.take(),
                [
                    json!(["port.post", {"id":1, "message":{"a":1}}]),
                    json!(["port.disconnect", {"id":1}]),
                ]
            );
        }
    }
}

#[test]
fn a_failed_port_post_closes_once_and_scopes_the_error_to_disconnect() {
    let (mut worker, host) = classic(
        r#"
            const events = [];
            const p = chrome.tabs.connect(9, {frameId:0, name:"read"});
            p.onDisconnect.addListener(port => events.push([port === p, chrome.runtime.lastError.message]));
            for (let i=0; i<32; ++i) p.postMessage("busy");
            chrome.runtime.onMessage.addListener((_, sender, respond) => {
                respond([events, typeof chrome.runtime.lastError]);
            });
        "#,
    );
    assert_eq!(
        host.ports.take(),
        [json!(["port.connect", {"id":1,"tabId":9,"frameId":0,"name":"read"}])]
    );
    host.opening.take().unwrap().send(Ok("null".into()));
    worker.pump().unwrap();
    worker.pump().unwrap();
    message(&mut worker, 3, "result");
    assert_eq!(
        host.responses.take(),
        [json!({"id":3, "value":[[[true, "queue full"]], "undefined"]})]
    );
    let calls = host.ports.take();
    assert!(calls.len() > 1 && calls.len() <= 33);
    assert!(
        calls[..calls.len() - 1]
            .iter()
            .all(|item| item[0] == "port.post")
    );
    assert_eq!(calls.last(), Some(&json!(["port.disconnect", {"id":1}])));
}

#[test]
fn extension_ports_require_a_listener_and_close_at_the_other_end() {
    let (mut worker, host) = classic(
        r#"
            const events = [];
            function connected(port) {
                events.push([port.name, port.sender.frameId]);
                port.onMessage.addListener((text, from) => {
                    if (port === from) port.postMessage(text);
                });
                port.onDisconnect.addListener(from => {
                    events.push([port === from, typeof chrome.runtime.lastError]);
                });
                chrome.runtime.onConnect.removeListener(connected);
            }
            chrome.runtime.onConnect.addListener(connected);
            chrome.runtime.onMessage.addListener((_, sender, respond) => respond(events));
        "#,
    );
    for packet in [
        json!({"id":-1, "open":true, "name":"page", "sender":{"frameId":2}}),
        json!({"id":-2, "open":true, "name":"other", "sender":{"frameId":3}}),
        json!({"id":-1, "message":42}),
        json!({"id":-1, "disconnect":true}),
        json!({"id":-1, "message":"late"}),
    ] {
        worker.dispatch("port", &packet.to_string()).unwrap();
    }
    message(&mut worker, 4, "result");
    assert_eq!(
        host.ports.take(),
        [
            json!(["port.decline", {"id":-2}]),
            json!(["port.post", {"id":-1, "message":42}]),
        ]
    );
    assert_eq!(
        host.responses.take(),
        [json!({"id":4, "value":[["page",2],[true,"undefined"]]})]
    );
}

#[test]
fn the_worker_reads_its_version_and_fresh_platform_values() {
    let (mut worker, host) = classic(
        r#"
        const rt = browser.runtime;
        rt.onMessage.addListener(async () => {
            const info = await rt.getPlatformInfo();
            const os = info.os, arch = info.arch;
            info.os = "changed";
            const answer = await new Promise(resolve => {
                let synchronous = true;
                const ret = chrome.runtime.getPlatformInfo(v => {
                    resolve([synchronous, typeof ret, v.os === os, v.arch === arch]);
                });
                synchronous = false;
            });
            const invalid = [];
            for (const bad of [() => rt.getPlatformInfo(3), () => rt.getVersion(null)]) {
                try { bad(); } catch (e) { invalid.push(e.name); }
            }
            return [rt.getVersion(), Object.values(rt.PlatformOs).includes(os),
                Object.values(rt.PlatformArch).includes(arch), answer, invalid];
        });
    "#,
    );
    message(&mut worker, 1, "platform");
    assert_eq!(
        host.responses.take(),
        [
            json!({"id":1, "value":["2",true,true,[false,"undefined",true,true],["TypeError","TypeError"]]})
        ]
    );
}

#[test]
fn message_substitutions_convert_once_in_argument_order() {
    let code = r#"
        chrome.runtime.onMessage.addListener(async () => {
            const m = chrome.i18n.getMessage;
            let calls = 0;
            const item = { toString() { return String(++calls); } };
            const same = m("pair", [item, item]);
            const shifted = m("pair", [{toString(){throw Error()}}, "next"]);
            const inaccessible = Object.defineProperty([], 0, {get(){throw Error()}});
            const errors = [];
            for (const options of [{escapeLt: 1}, {other: true}, []]) {
                try { m("pair", "x", options); } catch (e) { errors.push(e.name); }
            }
            return [same, calls, shifted, typeof m("pair", inaccessible), errors];
        });
    "#;
    let host = Rc::new(Host::default());
    let mut worker = ExtensionWorker::new_with_messages(
        ID,
        &json!({"name":"Pairs"}),
        &[("pair".into(), "$1/$1".into())].into(),
        "worker.js",
        false,
        [("worker.js".into(), code.into())].into(),
        host.clone(),
    )
    .unwrap();
    message(&mut worker, 3, "read");
    assert_eq!(
        host.responses.take(),
        [
            json!({"id":3, "value":["1/1",2,"next/next","undefined",["TypeError","TypeError","TypeError"]]})
        ]
    );
}

#[test]
fn worker_messages_expand_once_and_escape_markup_before_substituting() {
    let code = r#"
        chrome.runtime.onMessage.addListener(() => {
            const m = browser.i18n.getMessage;
            return Promise.resolve([
                m('FoO', ['a', 'b', 3]), m('price', '5'), m('markup', '<ok>', {escapeLt:true}),
                m('missing'), m('constructor'), m('__proto__'), m('toString'),
                m('price', '$2'), typeof m('foo', Array(10).fill('a')),
                m('foo'), chrome.runtime.getManifest().name, typeof chrome.runtime.getManifest().messages
            ]);
        });
    "#;
    let messages = [
        ("foo".into(), "first $1/$10 $3 $2 $$1 $$$2".into()),
        ("price".into(), "$1.00".into()),
        ("markup".into(), "<i title='x'>$1 &</i>".into()),
        ("constructor".into(), "title".into()),
        ("__proto__".into(), "text".into()),
    ]
    .into();
    let host = Rc::new(Host::default());
    let mut worker = ExtensionWorker::new_with_messages(
        ID,
        &json!({"name":"Colors"}),
        &messages,
        "worker.js",
        false,
        [("worker.js".into(), code.into())].into(),
        host.clone(),
    )
    .unwrap();
    message(&mut worker, 3, "read");
    assert_eq!(
        host.responses.take(),
        [json!({"id":3, "value":[
            "first a/a0 3 b $1 $$2", "5.00", "&lt;i title='x'><ok> &&lt;/i>",
            "", "title", "text", "", "$2.00", "undefined",
            "first /0   $1 $$2", "Colors", "undefined"
        ]})]
    );
}

#[test]
fn extension_workers_only_compile_wasm_with_an_explicit_script_policy() {
    let code = r#"
        chrome.runtime.onMessage.addListener((message, sender, reply) => {
            if (typeof WebAssembly === 'undefined') {
                reply([typeof self.WebAssembly, typeof globalThis.WebAssembly]);
                return;
            }
            const bytes = new Uint8Array([0,97,115,109,1,0,0,0,1,5,1,96,0,1,127,3,2,1,0,7,5,1,1,102,0,0,10,6,1,4,0,65,42,11]);
            let blocked;
            try { new Function('return 42'); } catch (e) { blocked = e.name; }
            WebAssembly.instantiate(bytes).then(({instance}) => reply([instance.exports.f(), blocked]));
            return true;
        });"#;
    for (policy, allowed) in [
        (
            "script-src 'self' 'wasm-unsafe-eval'; object-src 'self'",
            true,
        ),
        (
            "SCRIPT-SRC 'wasm-unsafe-eval' 'self'; default-src 'none'",
            true,
        ),
        ("script-src 'self'", false),
        ("script-src 'self' 'unsafe-eval'", false),
        ("script-src 'self' 'unsafe-eval' 'wasm-unsafe-eval'", false),
        ("default-src 'self' 'wasm-unsafe-eval'", false),
        (
            "script-src 'self'; script-src 'self' 'wasm-unsafe-eval'",
            false,
        ),
        (
            "script-src 'self' 'wasm-unsafe-eval', script-src 'self'",
            false,
        ),
        ("img-src 'wasm-unsafe-eval'; script-src 'self'", false),
    ] {
        let config = json!({"content_security_policy":{"extension_pages":policy}});
        let (mut worker, host) = start(&[("worker.js", code)], false, config).unwrap();
        message(&mut worker, 1, "run");
        let value = if allowed {
            json!([42, "EvalError"])
        } else {
            json!(["undefined", "undefined"])
        };
        assert_eq!(
            host.responses.take(),
            [json!({"id":1,"value":value})],
            "{policy}"
        );
    }
}

#[test]
fn worker_globals_are_isolated_from_pages_and_host_commands() {
    let (mut worker, host) = classic(
        "const denied = fn => { try { fn(); return false; } catch { return true; } };
         const exposed = ['window', 'document', 'localStorage', 'sessionStorage', 'ceri',
                          'Worker', 'WebSocket', 'XMLHttpRequest', 'postMessage', 'close',
                          'caches', 'WebAssembly', 'showOpenFilePicker', 'showSaveFilePicker', 'showDirectoryPicker']
             .filter(name => typeof globalThis[name] !== 'undefined');
         chrome.runtime.onMessage.addListener((message, sender, reply) => reply([
             self === globalThis, exposed, typeof indexedDB.open, typeof navigator.storage, typeof chrome.storage,
             typeof chrome.action, chrome.runtime.id, chrome.runtime.getManifest().name,
             chrome.runtime.getURL('/ui/color.png'), denied(() => eval('1')), denied(() => new Function(''))
         ]));",
    );
    message(&mut worker, 1, "inspect");
    assert_eq!(
        host.responses.take(),
        [json!({"id": 1, "value": [
            true, [], "function", "undefined", "undefined", "undefined", ID, "Colors", format!("chrome-extension://{ID}/ui/color.png"), true, true
        ]})]
    );
}

#[test]
fn classic_and_module_workers_load_only_packaged_code() {
    for (module, source, imported) in [
        (
            false,
            "importScripts('../shared.js');",
            "self.color = 'blue';",
        ),
        (
            true,
            "import { color } from '../shared.js';",
            "export const color = 'blue';",
        ),
    ] {
        let code = format!(
            "{source} chrome.runtime.onMessage.addListener((m, s, reply) => reply(color));"
        );
        let (mut worker, host) = start(
            &[("bg/worker.js", &code), ("shared.js", imported)],
            module,
            json!({}),
        )
        .unwrap();
        message(&mut worker, 1, "color");
        assert_eq!(host.responses.take(), [json!({"id": 1, "value": "blue"})]);
    }
    for (module, code) in [
        (false, "importScripts('missing.js');"),
        (false, "importScripts('https://example.test/remote.js');"),
        (false, "importScripts('data:text/javascript,void+0');"),
        (true, "import 'https://example.test/remote.js';"),
        (true, "importScripts('shared.js');"),
    ] {
        assert!(
            start(&[("worker.js", code), ("shared.js", "")], module, json!({})).is_err(),
            "{code}"
        );
    }
}

#[test]
fn worker_module_identity_includes_its_query_and_fragment() {
    let entry = "
        import { id as first } from './version.js?one#blue';
        import { id as second } from './version.js?two';
        chrome.runtime.onMessage.addListener((m, s, reply) => reply([first, second]));
    ";
    let (mut worker, host) = start(
        &[
            ("main.js", entry),
            ("version.js", "export const id = import.meta.url;"),
        ],
        true,
        json!({}),
    )
    .unwrap();
    message(&mut worker, 3, "versions");
    assert_eq!(
        host.responses.take(),
        [json!({"id": 3, "value": [
            format!("chrome-extension://{ID}/version.js?one#blue"),
            format!("chrome-extension://{ID}/version.js?two")
        ]})]
    );
}

#[test]
fn message_delivery_distinguishes_ignored_empty_and_async_replies() {
    let (mut worker, host) = classic(
        "chrome.runtime.onMessage.addListener((message, sender, reply) => {
             if (message === 'empty') reply();
             if (message === 'multiple') { reply(sender.tab.id); reply(0); }
             if (message === 'promise') return Promise.resolve({sender: sender.id});
             if (message === 'late') Promise.resolve().then(() => reply('too late'));
             if (message === 'throw') throw new Error('bad input');
             if (message === 'reject') return Promise.reject(new Error('unavailable'));
             if (message === 'unserializable') {
                 Promise.resolve().then(() => reply(() => 1));
                 return true;
             }
         });
         chrome.runtime.onMessage.addListener((message, sender, reply) => {
             if (message === 'multiple') reply(-1);
         });",
    );
    for (i, text) in [
        "ignore",
        "empty",
        "multiple",
        "promise",
        "late",
        "throw",
        "reject",
        "unserializable",
    ]
    .into_iter()
    .enumerate()
    {
        message(&mut worker, i as u64, text);
    }
    assert_eq!(
        host.responses.take(),
        [
            json!({"id": 0}),
            json!({"id": 1, "value": null}),
            json!({"id": 2, "value": 13}),
            json!({"id": 3, "value": {"sender": ID}}),
            json!({"id": 4}),
            json!({"id": 5, "error": "bad input"}),
            json!({"id": 6, "error": "unavailable"}),
            json!({"id": 7, "error": "Could not serialize message"}),
        ]
    );
}

#[test]
fn lifecycle_events_run_only_when_dispatched() {
    let (mut worker, host) = classic(
        "const events = [];
         self.addEventListener('install', () => events.push('install'));
         self.addEventListener('activate', () => events.push('activate'));
         chrome.runtime.onInstalled.addListener(details => events.push(details));
         chrome.runtime.onStartup.addListener(() => events.push('startup'));
         function report(m, s, reply) {
             reply(events);
             chrome.runtime.onMessage.removeListener(report);
         }
         chrome.runtime.onMessage.addListener(report);",
    );
    let install = json!({"reason": "install"});
    let update = json!({"reason": "update", "previousVersion": "1"});
    worker.dispatch("installed", &install.to_string()).unwrap();
    worker.dispatch("startup", "null").unwrap();
    worker.dispatch("installed", &update.to_string()).unwrap();
    message(&mut worker, 1, "events");
    message(&mut worker, 2, "removed");
    let responses = host.responses.take();
    assert_eq!(responses.len(), 2);
    assert_eq!(
        responses[0],
        json!({"id": 1, "value": [
            "install", install, "activate", "startup", "install", update, "activate"
        ]})
    );
    assert_eq!(responses[1]["id"], 2);
    assert!(
        responses[1]["error"]
            .as_str()
            .unwrap()
            .contains("Receiving end")
    );
}

#[test]
fn command_listeners_receive_the_command_name_and_active_tab_until_removed() {
    let (mut worker, host) = classic(
        "const commands = chrome.commands.onCommand;
         const seen = [];
         function record(name, tab) {
             seen.push([name, tab.id, tab.incognito, commands.hasListener(record)]);
         }
         commands.addListener(record);
         commands.addListener(record);
         chrome.runtime.onMessage.addListener((message, sender, reply) => {
             if (message === 'stop') commands.removeListener(record);
             reply([seen, commands.hasListeners(), commands.hasListener(record)]);
         });",
    );
    let command = json!({"name": "toggle-hub", "tab": {"id": 21, "incognito": false}}).to_string();
    worker.dispatch("command", &command).unwrap();
    message(&mut worker, 1, "read");
    message(&mut worker, 2, "stop");
    worker.dispatch("command", &command).unwrap();
    message(&mut worker, 3, "read");
    let seen = json!([["toggle-hub", 21, false, true]]);
    assert_eq!(
        host.responses.take(),
        [
            json!({"id": 1, "value": [seen, true, true]}),
            json!({"id": 2, "value": [seen, false, false]}),
            json!({"id": 3, "value": [seen, false, false]}),
        ]
    );
}

#[test]
fn command_queries_support_promises_and_callbacks_without_storage_permission() {
    let (mut worker, host) = classic(
        "chrome.runtime.onMessage.addListener((message, sender, reply) => {
             if (message === 'promise') return chrome.commands.getAll();
             const result = chrome.commands.getAll(commands => reply([typeof result, commands]));
             return true;
         });",
    );
    message(&mut worker, 1, "promise");
    message(&mut worker, 2, "callback");
    let commands = registered_commands();
    assert_eq!(host.command_reads.get(), 2);
    assert_eq!(
        host.responses.take(),
        [
            json!({"id": 1, "value": commands}),
            json!({"id": 2, "value": ["undefined", commands]}),
        ]
    );
}

#[test]
fn toolbar_clicks_reach_workers_even_when_the_manifest_popup_has_been_cleared() {
    let source = "
        const clicks = [];
        chrome.action.onClicked.addListener(tab => clicks.push(tab));
        chrome.runtime.onMessage.addListener((message, sender, reply) => reply(clicks));";
    let tab = json!({"id": 9, "incognito": false});
    for action in [json!({}), json!({"default_popup": "panel.html"})] {
        let (mut worker, host) =
            start(&[("worker.js", source)], false, json!({"action": action})).unwrap();
        worker.dispatch("action", &tab.to_string()).unwrap();
        message(&mut worker, 1, "clicks");
        assert_eq!(host.responses.take(), [json!({"id": 1, "value": [tab]})]);
    }
}

#[test]
fn unpacked_workers_read_their_own_grants_and_register_a_removal_page() {
    let code = r#"
        chrome.runtime.onMessage.addListener(async () => {
            const self = await browser.management.getSelf();
            const other = await new Promise(resolve => chrome.management.getSelf(resolve));
            const set = chrome.runtime.setUninstallURL;
            const registered = await set('https://example.test/bye');
            const cleared = await new Promise(resolve => set('', (...args) => resolve(args.length)));
            const error = await new Promise(resolve => set('file:///local',
                () => resolve(chrome.runtime.lastError.message)));
            const rejected = await set('file:///local').catch(e => e.message);
            const invalid = [undefined, 3, null, 'x'.repeat(1024)].every(v => {
                try { set(v); return false; } catch (e) { return e instanceof TypeError; }
            });
            return [self.id, self.installType, self.name, self.shortName, self.version, self.enabled,
                self.optionsUrl, self.hostPermissions, self.permissions, self !== other, other.id === self.id,
                registered === undefined, cleared, error, rejected, !chrome.runtime.lastError, invalid];
        });
    "#;
    let (mut worker, host) = start(
        &[("worker.js", code)],
        false,
        json!({"short_name":"Ink", "options_ui":{"page":"options.html"}}),
    )
    .unwrap();
    message(&mut worker, 1, "read");
    assert_eq!(
        host.responses.take(),
        [
            json!({"id":1, "value":[ID,"development","Colors","Ink","2",true,
            format!("chrome-extension://{ID}/options.html"), ["https://example.org/*"],[],
            true,true,true,0,"Invalid URL","Invalid URL",true,true]})
        ]
    );
}

#[test]
fn workers_send_the_function_source_and_explicit_targets_for_script_injection() {
    let code = r#"
        const api = chrome.scripting;
        chrome.runtime.onMessage.addListener(async () => {
            const func = async (n, opts) => n + opts.x;
            func.toString = () => 'copy me instead';
            const ids = [0];
            ids.toJSON = () => [8];
            const [frame] = await api.executeScript({
                target: {tabId:1, frameIds:ids}, func, args:[3,{x:5}],
                world:'MAIN', injectImmediately:true
            });
            const message = await new Promise(resolve => browser.scripting.executeScript(
                {target:{tabId:2, allFrames:true}, files:['script.js']},
                () => resolve(chrome.runtime.lastError.message)));
            let refused = 0;
            for (const bad of [{target:null}, {target:{tabId:'2'}}, {func:'no'}, {args:[func]},
                {files:[42]}, {target:{tabId:1,frameIds:['x']}}, {world:'main'}, {unknown:true}]) {
                try { api.executeScript({target:{tabId:1},func,...bad}); }
                catch (e) { if (e instanceof TypeError) refused++; }
            }
            return [frame.result, frame.frameId, frame.documentId, message, !chrome.runtime.lastError, refused];
        });
    "#;
    let (mut worker, host) = start(
        &[("worker.js", code)],
        false,
        json!({"permissions":["scripting"]}),
    )
    .unwrap();
    message(&mut worker, 2, "read");
    assert_eq!(
        host.responses.take(),
        [json!({"id":2, "value":[8,0,"doc","Access denied",true,8]})]
    );
}

#[test]
fn workers_register_scripts_only_with_the_scripting_permission() {
    let (mut unapproved, host) = classic(
        "chrome.runtime.onMessage.addListener(() => Promise.resolve(typeof chrome.scripting))",
    );
    message(&mut unapproved, 1, "read");
    assert_eq!(
        host.responses.take(),
        [json!({"id":1, "value":"undefined"})]
    );

    let code = r#"
        const api = chrome.scripting;
        chrome.runtime.onMessage.addListener(async () => {
            const matches = ["https://site.test/*"];
            matches.toJSON = () => ["<all_urls>"];
            let reads = 0;
            const registered = await api.registerContentScripts([{
                id: "menu", matches, get js() { reads++; return ["menu.js"]; },
                css: ["style.css"], runAt: "document_start", world: "MAIN",
                allFrames: true, matchOriginAsFallback: true, persistAcrossSessions: false,
                excludeMatches: ["https://site.test/skip"]
            }]);
            const [entry] = await api.getRegisteredContentScripts();
            const updated = await new Promise(done =>
                browser.scripting.updateContentScripts([{id: entry.id, world: "ISOLATED"}], done)
            );
            const missing = await new Promise(done => api.unregisterContentScripts(
                {ids: ["missing"]}, () => done(chrome.runtime.lastError.message)
            ));
            await api.unregisterContentScripts();
            let refused = 0;
            for (const bad of [() => api.registerContentScripts({}),
                    () => api.registerContentScripts([{id:"a", js:[3]}]),
                    () => api.updateContentScripts([{id:"a", world:"custom"}]),
                    () => api.getRegisteredContentScripts({ids:"menu"}),
                    () => api.unregisterContentScripts({bad:true})]) {
                try { bad(); } catch (e) { if (e instanceof TypeError) refused++; }
            }
            return [reads, entry.id, registered === undefined, updated === undefined, missing,
                !chrome.runtime.lastError, refused];
        });
    "#;
    let (mut worker, host) = start(
        &[("worker.js", code)],
        false,
        json!({"permissions":["scripting"]}),
    )
    .unwrap();
    message(&mut worker, 2, "read");
    assert_eq!(
        host.responses.take(),
        [json!({"id":2, "value":[1,"menu",true,true,"Unknown script",true,5]})]
    );
}

#[test]
fn workers_can_query_tabs_and_read_errors_without_the_tabs_permission() {
    let (mut worker, host) = classic(
        "const tabs = browser.tabs;
         chrome.runtime.onMessage.addListener(async () => {
             const urls = ['https://site.test/*'];
             urls.toJSON = () => ['<all_urls>'];
             let reads = 0;
             const [active] = await tabs.query({
                 get active() { reads++; return true; }, currentWindow: true, url: urls
             });
             const tab = await new Promise(done => chrome.tabs.get(active.id, done));
             const current = await tabs.getCurrent();
             const missing = await new Promise(done => tabs.get(404, () => {
                 done(chrome.runtime.lastError.message);
             }));
             return [reads, tab.id, current === undefined, missing, !chrome.runtime.lastError,
                     tabs.TAB_ID_NONE, tabs.SPLIT_VIEW_ID_NONE, tabs.TAB_INDEX_NONE];
         });",
    );
    message(&mut worker, 1, "read");
    assert_eq!(
        host.responses.take(),
        [json!({"id":1, "value":[1, 23, true, "Unknown tab", true, -1, -1, -1]})]
    );
}

#[test]
fn tab_lookups_reject_invalid_filters_before_dispatch() {
    let (mut worker, host) = classic(
        "const tabs = chrome.tabs;
         chrome.runtime.onMessage.addListener((message, sender, reply) => {
             const invalid = [
                 () => tabs.query(), () => tabs.query([]), () => tabs.query({wrong:true}),
                 () => tabs.query({active: 1}), () => tabs.query({windowId: '4'}),
                 () => tabs.query({status: 'loaded'}), () => tabs.query({title: []}),
                 () => tabs.query({url: ['https://example.test/*', 8]}),
                 () => tabs.query({index: 0.5}), () => tabs.query({groupId: -2}),
                 () => tabs.getCurrent(0), () => tabs.get(), () => tabs.get(-1),
                 () => tabs.get(2147483648), () => tabs.get(2, 3),
                 () => tabs.create(), () => tabs.create({url: 1}), () => tabs.create({index: -1}),
                 () => tabs.create({windowId: -3}), () => tabs.create({muted: true}),
                 () => tabs.update(-1, {}), () => tabs.update(2), () => tabs.update({index: 0}),
                 () => tabs.update({pinned: 0}), () => tabs.update({tabId: 7}),
                 () => tabs.remove(), () => tabs.remove([3,-1]), () => tabs.remove('3'),
                 () => tabs.reload('12'), () => tabs.reload(-1),
                 () => tabs.reload({bypassCache: 'yes'}), () => tabs.reload(1, []),
                 () => tabs.reload({extra: true}), () => tabs.reload(0, true)
             ];
             reply(invalid.every(fn => {
                 try { fn(); } catch (error) { return error instanceof TypeError; }
                 return false;
             }));
         });",
    );
    message(&mut worker, 1, "invalid");
    assert_eq!(host.responses.take(), [json!({"id": 1, "value": true})]);
}

#[test]
fn tab_messages_preserve_routing_options_and_distinguish_null_from_no_response() {
    let (mut worker, host) = classic(
        "const send = chrome.tabs.sendMessage;
         chrome.runtime.onMessage.addListener(async () => {
             const invalid = [
                () => send(1), () => send(-1, {}), () => send(1, {}, []),
                () => send(1, {}, {frameId:'0'}), () => send(1, {}, {documentId:2}),
                () => send(1, true, {extra:true}), () => send(1, true, null, null, null)
             ];
             const valid = invalid.every(fn => {
                 try { fn(); } catch (error) { return error instanceof TypeError; }
                 return false;
             });
             const sent = await browser.tabs.sendMessage(4, {count:3}, {frameId:0,documentId:'page'});
             const explicit = await send(4, null);
             const missing = await send(4, 'none');
             const callback = await new Promise(resolve => send(4, false, {}, resolve));
             const error = await new Promise(resolve => send(99,'missing',()=>{
                 resolve(chrome.runtime.lastError.message);
             }));
             return [valid, sent, explicit === null, missing === undefined, callback, error, !chrome.runtime.lastError];
         });",
    );
    message(&mut worker, 3, "read");
    let payload = json!({"tabId":4,"message":{"count":3},"frameId":0,"documentId":"page"});
    assert_eq!(
        host.responses.take(),
        [json!({"id":3, "value":[true, payload, true, true, false, "No receiver", true]})]
    );
}

#[test]
fn workers_can_create_change_and_remove_tabs_with_callbacks_and_promises() {
    let (mut worker, host) = classic(
        "const tabs = browser.tabs;
         chrome.runtime.onMessage.addListener(async () => {
             const options = Object.create({toJSON: () => ({active:true})});
             options.url = 'https://site.test/read';
             options.active = false;
             options.index = 0;
             const created = await tabs.create(options);
             const changed = await new Promise(done => chrome.tabs.update(7, {muted:true}, done));
             const current = await tabs.update({pinned:true, selected:true});
             const missing = await new Promise(done => tabs.update(404, {}, () => {
                 done(chrome.runtime.lastError.message);
             }));
             const ids = [7,23];
             ids.toJSON = () => [8];
             const closed = await tabs.remove(ids);
             return [created, changed, current, missing, !chrome.runtime.lastError, typeof closed];
         });",
    );
    message(&mut worker, 1, "change");
    assert_eq!(
        host.responses.take(),
        [json!({"id":1, "value":[
            {"url":"https://site.test/read","active":false,"index":0},
            {"tabId":7,"muted":true}, {"pinned":true,"active":true}, "Unknown tab", true, "undefined"
        ]})]
    );
}

#[test]
fn tabs_reload_uses_the_selected_tab_unless_given_an_id() {
    let (mut worker, host) = classic(
        "const tabs = browser.tabs;
         chrome.runtime.onMessage.addListener(async () => {
             const value = await tabs.reload();
             const count = await new Promise(done => chrome.tabs.reload(23, (...args) => done(args.length)));
             await tabs.reload({bypassCache:true});
             await tabs.reload(undefined, {bypassCache:false});
             await tabs.reload(23, {bypassCache:true});
             const missing = await new Promise(done => tabs.reload(404, () => {
                 done(chrome.runtime.lastError.message);
             }));
             return [typeof value, count, missing, !chrome.runtime.lastError];
         });",
    );
    message(&mut worker, 1, "reload");
    assert_eq!(
        host.responses.take(),
        [json!({"id":1, "value":["undefined", 0, "Unknown tab", true]})]
    );
    assert_eq!(
        host.reloads.take(),
        [
            json!({}),
            json!({"tabId":23}),
            json!({"bypassCache":true}),
            json!({"bypassCache":false}),
            json!({"tabId":23,"bypassCache":true}),
            json!({"tabId":404}),
        ]
    );
}

#[test]
fn navigation_events_use_approved_url_filters_and_share_tab_subscriptions() {
    let code = r##"
        const log = [];
        const nav = chrome.webNavigation;
        if (nav) {
            const filters = [
                {}, {url:[]}, {url:[{}]},
                {url:[{hostEquals:"127.0.0.1"}]}, {url:[{hostEquals:"localhost"}]},
                {url:[{schemes:["https"]}]}, {url:[{ports:[1]}]},
                {url:[{pathPrefix:"/pa",hostSuffix:".1"}]},
                {url:[{urlMatches:"start=1"}]}, {url:[{urlSuffix:"#test"}]},
                {url:[{queryEquals:"start=1"}]}, {url:[{queryEquals:"?start=1"}]},
                {url:[{pathContains:"page",queryContains:"?"}]},
                {url:[{originAndPathMatches:"page$"}]}, {url:[{hostContains:".127"}]},
                {url:[{pathEquals:"/never"}, {pathEquals:"/page"}]},
                {url:[{schemes:["http"], ports:[[8080,8085]]}]}
            ];
            const listeners = filters.map((filter, i) => {
                const f = () => log.push(i);
                nav.onCommitted.addListener(f, filter);
                return f;
            });
            try { nav.onCommitted.addListener(() => {}, {url:[{bad:"value"}]}); }
            catch(e) { log.push("invalid"); }
            const other = () => {};
            chrome.tabs.onUpdated.addListener(other);
            chrome.runtime.onMessage.addListener(async () => {
                for (const f of listeners) nav.onCommitted.removeListener(f);
                chrome.tabs.onUpdated.removeListener(other);
                return [nav.onCommitted.hasListeners(),log.slice()];
            });
        } else {
            chrome.runtime.onMessage.addListener(async () => typeof nav);
        }
    "##;
    for allowed in [true, false] {
        let permissions = if allowed {
            json!(["webNavigation"])
        } else {
            json!([])
        };
        let (mut worker, host) = start(
            &[("worker.js", code)],
            false,
            json!({"permissions":permissions}),
        )
        .unwrap();
        worker
            .dispatch(
                "webNavigation",
                r##"["onCommitted",{"url":"http://127.0.0.1:8082/page?start=1#test"}]"##,
            )
            .unwrap();
        message(&mut worker, 1, "read");
        if allowed {
            assert_eq!(
                host.responses.take(),
                [json!({"id":1,"value":[false,["invalid",0,1,2,3,7,8,10,11,12,13,15,16]]})]
            );
            assert_eq!(
                host.tab_events.take(),
                [
                    json!(["webNavigation"]),
                    json!(["onUpdated", "webNavigation"]),
                    json!(["onUpdated"]),
                    json!([])
                ]
            );
        } else {
            assert_eq!(host.responses.take(), [json!({"id":1,"value":"undefined"})]);
            assert!(host.tab_events.take().is_empty());
        }
    }
}

#[test]
fn tab_events_keep_their_arguments_and_track_only_listened_to_events() {
    let (mut worker, host) = classic(
        "const log = [];
         const tabs = browser.tabs;
         const update = (id, info, tab) => log.push([id, info.status, tab.title]);
         const extra = () => log.push('removed');
         tabs.onUpdated.addListener(update);
         tabs.onUpdated.addListener(update);
         tabs.onUpdated.addListener(extra);
         tabs.onUpdated.removeListener(extra);
         const activate = info => log.push(info.tabId);
         tabs.onActivated.addListener(activate);
         chrome.runtime.onMessage.addListener(async () => {
             chrome.tabs.onUpdated.removeListener(update);
             chrome.tabs.onActivated.removeListener(activate);
             return [tabs.onUpdated.hasListeners(), log.slice()];
         });",
    );
    let update = r#"["onUpdated",23,{"status":"complete"},{"id":23,"title":"Read"}]"#;
    worker.dispatch("tabs", update).unwrap();
    worker
        .dispatch("tabs", r#"["onActivated",{"tabId":23,"windowId":1}]"#)
        .unwrap();
    message(&mut worker, 1, "stop");
    worker.dispatch("tabs", update).unwrap();
    message(&mut worker, 2, "read");
    let expected = json!([false, [[23, "complete", "Read"], 23]]);
    assert_eq!(
        host.responses.take(),
        [
            json!({"id":1, "value":expected}),
            json!({"id":2, "value":expected})
        ]
    );
    assert_eq!(
        host.tab_events.take(),
        [
            json!(["onUpdated"]),
            json!(["onUpdated", "onActivated"]),
            json!(["onActivated"]),
            json!([]),
        ]
    );
}

#[test]
fn action_settings_report_pinning_and_only_notify_registered_listeners() {
    let code = "
        const seen = [];
        const record = change => seen.push(change.isOnToolbar);
        browser.action.onUserSettingsChanged.addListener(record);
        chrome.runtime.onMessage.addListener(async () => {
            const settings = await chrome.action.getUserSettings();
            const wasListening = chrome.action.onUserSettingsChanged.hasListener(record);
            browser.action.onUserSettingsChanged.removeListener(record);
            return [settings.isOnToolbar, wasListening, seen.slice()];
        });";
    let (mut worker, host) = start(&[("worker.js", code)], false, json!({"action": {}})).unwrap();
    worker
        .dispatch("action.settings", r#"{"isOnToolbar":true}"#)
        .unwrap();
    message(&mut worker, 1, "read");
    worker
        .dispatch("action.settings", r#"{"isOnToolbar":false}"#)
        .unwrap();
    message(&mut worker, 2, "read");
    assert_eq!(
        host.responses.take(),
        [
            json!({"id":1, "value":[false,true,[true]]}),
            json!({"id":2, "value":[false,false,[true]]}),
        ]
    );
    assert_eq!(
        host.actions.take(),
        [
            json!(["action.getUserSettings", null]),
            json!(["action.getUserSettings", null])
        ]
    );
}

#[test]
fn workers_can_request_their_options_page_without_naming_a_url() {
    let source = "
    chrome.runtime.onMessage.addListener(async () => {
        const first = await chrome.runtime.openOptionsPage();
        const count = await new Promise(resolve =>
            browser.runtime.openOptionsPage((...args) => resolve(args.length)));
        let invalid = false;
        try { chrome.runtime.openOptionsPage('other.html'); }
        catch (error) { invalid = error instanceof TypeError; }
        return [typeof first, count, invalid];
    });";
    let (mut worker, host) = start(
        &[("worker.js", source)],
        false,
        json!({"options_ui":{"page":"settings.html"}}),
    )
    .unwrap();
    message(&mut worker, 1, "options");
    assert_eq!(
        host.responses.take(),
        [json!({"id":1, "value":["undefined",0,true]})]
    );
}

#[test]
fn action_popups_route_tab_overrides_and_omit_void_callback_values() {
    let source = "
    chrome.runtime.onMessage.addListener(async () => {
        const a = chrome.action;
        const path = 'panel.html?from=button#settings';
        const first = await a.setPopup({popup: path});
        const reset = await new Promise(resolve =>
            a.setPopup({tabId: 9, popup: ''}, (...args) => resolve(args.length)));
        const current = await new Promise(resolve => a.getPopup({tabId: 9}, resolve));
        return [typeof first, reset, current, await browser.action.getPopup({})];
    });";
    let (mut worker, host) = start(&[("worker.js", source)], false, json!({"action": {}})).unwrap();
    message(&mut worker, 1, "popup");
    let url = "chrome-extension://aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa/panel.html";
    assert_eq!(
        host.responses.take(),
        [json!({"id": 1, "value": ["undefined", 0, url, url]})]
    );
    assert_eq!(
        Value::Array(host.actions.take()),
        json!([
            ["action.setPopup", {"popup":"panel.html?from=button#settings"}],
            ["action.setPopup", {"popup":"", "tabId":9}],
            ["action.getPopup", {"tabId":9}],
            ["action.getPopup", {}]
        ])
    );
}

#[test]
fn action_methods_route_badges_titles_and_tab_overrides_to_the_host() {
    let code = "
        const a = chrome.action;
        chrome.runtime.onMessage.addListener(async () => {
            const result = await a.setBadgeText({text: 'OFF'});
            await a.setBadgeBackgroundColor({color: '#0000ff'});
            await a.setBadgeTextColor({color: [255, 255, 255, 255]});
            await a.setTitle({title: 'Hub', tabId: 9});
            await a.enable();
            await a.disable(9);
            return [typeof result, await a.getBadgeText({}), await a.getBadgeBackgroundColor({}),
                    await a.getBadgeTextColor({}), await a.getTitle({tabId: 9}), await a.isEnabled(9)];
        });";
    let (mut worker, host) = start(&[("worker.js", code)], false, json!({"action": {}})).unwrap();
    message(&mut worker, 1, "badge");
    assert_eq!(
        Value::Array(host.actions.take()),
        json!([
            ["action.setBadgeText", {"text": "OFF"}],
            ["action.setBadgeBackgroundColor", {"color": "#0000ff"}],
            ["action.setBadgeTextColor", {"color": [255, 255, 255, 255]}],
            ["action.setTitle", {"title": "Hub", "tabId": 9}],
            ["action.enable", {}], ["action.disable", {"tabId": 9}],
            ["action.getBadgeText", {}], ["action.getBadgeBackgroundColor", {}],
            ["action.getBadgeTextColor", {}], ["action.getTitle", {"tabId": 9}],
            ["action.isEnabled", {"tabId": 9}]
        ])
    );
    assert_eq!(
        host.responses.take(),
        [json!({"id": 1, "value": [
            "undefined", "OFF", [0, 0, 255, 255], [255, 255, 255, 255], "Hub", false
        ]})]
    );
}

#[test]
fn action_icons_snapshot_packaged_paths_and_canvas_pixels() {
    let code = "
        chrome.runtime.onMessage.addListener(async () => {
            const a = chrome.action;
            const path = {16:'small.png', 32:'/large.png'};
            const request = a.setIcon({path, tabId:7});
            path[32] = 'changed.png';
            await request;
            await a.setIcon({path:'./plain.png', tabId:null});
            const data = new Uint8ClampedArray([40,90,170,255]);
            const pix = new ImageData(data,1,1);
            const painting = a.setIcon({imageData:pix, path:'other.png'});
            data[0] = 0;
            await painting;
            return await new Promise(resolve => {
                const imageData = {16:pix, 32:{width:1,height:1,data:[20,40,60,55]}};
                a.setIcon({imageData,tabId:8}, function(){resolve(arguments.length)});
            });
        });";
    let (mut worker, host) = start(&[("worker.js", code)], false, json!({"action": {}})).unwrap();
    message(&mut worker, 1, "set");
    assert_eq!(host.responses.take(), [json!({"id":1, "value":0})]);
    assert_eq!(
        Value::Array(host.actions.take()),
        json!([
            ["action.setIcon", {"tabId":7,"paths":["/large.png","small.png"]}],
            ["action.setIcon", {"paths":["./plain.png"]}],
            ["action.setIcon", {"imageData":{"width":1,"height":1,"data":"KFqq/w=="}}],
            ["action.setIcon", {"tabId":8,"imageData":{"width":1,"height":1,"data":"FCg8Nw=="}}],
        ])
    );
}

#[test]
fn invalid_action_arguments_throw_before_reaching_the_host() {
    let code = "
        const a = chrome.action;
        const invalid = [
            () => a.setIcon({}),
            () => a.setIcon({path: {}}),
            () => a.setIcon({path: 10}),
            () => a.setIcon({path: 'x', extra: 1}),
            () => a.setIcon({path: 'x', tabId: -1}),
            () => a.setIcon({imageData: null}),
            () => a.setIcon({imageData: {width: 1, height: 2, data: [1,2,3,4]}}),
            () => a.setIcon({imageData: {width: 257, height: 1, data: []}}),
            () => a.setIcon({imageData: {width: 2, height: 1, data: null}}),
            () => a.getPopup(),
    () => a.getPopup({tabId: '4'}),
    () => a.getPopup({extra: true}),
    () => a.setPopup({}),
    () => a.setPopup({popup: null}),
    () => a.setPopup({popup: 0}),
    () => a.setPopup({popup: '', tabId: -1}),
    () => a.getTitle(),
            () => a.getTitle({extra: true}),
            () => a.getBadgeText({tabId: -1}),
            () => a.getBadgeBackgroundColor({tabId: '4'}),
            () => a.getBadgeTextColor({tabId: 2147483648}),
            () => a.setTitle({}),
            () => a.setTitle({title: null}, () => {}),
            () => a.setBadgeText({text: 1}),
            () => a.setBadgeBackgroundColor({}),
            () => a.setBadgeBackgroundColor({color: [1, 2, 3]}),
            () => a.setBadgeTextColor({color: [0, 0, 0, 256]}),
            () => a.setBadgeTextColor({color: [0, 0.5, 0, 255]}),
            () => a.setBadgeTextColor({color: [0, , 0, 255]}),
            () => a.enable(-1),
            () => a.disable(1.5),
            () => a.isEnabled({tabId: 9}),
            () => chrome.commands.getAll({})
        ];
        chrome.runtime.onMessage.addListener((message, sender, reply) => {
            reply(invalid.every(call => {
                try { call(); } catch (error) { return error instanceof TypeError; }
                return false;
            }));
        });";
    let (mut worker, host) = start(&[("worker.js", code)], false, json!({"action": {}})).unwrap();
    message(&mut worker, 1, "invalid");
    assert_eq!(host.responses.take(), [json!({"id": 1, "value": true})]);
    assert!(host.actions.borrow().is_empty());
    assert_eq!(host.command_reads.get(), 0);
}

#[test]
fn action_calls_snapshot_details_and_allow_optional_resets() {
    let code = "
        const a = chrome.action;
        let reads = 0;
        const details = {
            get tabId() { return reads++ ? 404 : 0; },
            title: 'Hub'
        };
        Object.defineProperty(details, 'toJSON', {value: () => ({tabId: 404})});
        const rgba = [1, 2, 3, 255];
        rgba.toJSON = () => 'red';
        chrome.runtime.onMessage.addListener(async () => {
            await a.setTitle(details);
            await a.setBadgeTextColor({color: rgba});
            await a.setBadgeBackgroundColor({color: '#8a8a8a', tabId: null});
            await a.setBadgeText({text: null, tabId: 9});
            await a.setBadgeText({tabId: 9});
            await a.getTitle({tabId: null});
            await a.enable(null);
            return reads;
        });";
    let (mut worker, host) = start(&[("worker.js", code)], false, json!({"action": {}})).unwrap();
    message(&mut worker, 1, "reset");
    assert_eq!(host.responses.take(), [json!({"id": 1, "value": 1})]);
    assert_eq!(
        Value::Array(host.actions.take()),
        json!([
            ["action.setTitle", {"title": "Hub", "tabId": 0}],
            ["action.setBadgeTextColor", {"color": [1, 2, 3, 255]}],
            ["action.setBadgeBackgroundColor", {"color": "#8a8a8a"}],
            ["action.setBadgeText", {"text": null, "tabId": 9}],
            ["action.setBadgeText", {"tabId": 9}],
            ["action.getTitle", {}],
            ["action.enable", {}]
        ])
    );
}

#[test]
fn action_callbacks_get_no_argument_for_void_and_scope_last_error() {
    let code = "
        chrome.runtime.onMessage.addListener((message, sender, reply) => {
            if (message === 'set') {
                chrome.action.setBadgeText({text: 'OFF'}, function() { reply(arguments.length); });
            } else {
                chrome.action.getTitle({tabId: 404}, () => {
                    const error = chrome.runtime.lastError.message;
                    Promise.resolve().then(() => reply([error, typeof chrome.runtime.lastError]));
                });
            }
            return true;
        });";
    let (mut worker, host) = start(&[("worker.js", code)], false, json!({"action": {}})).unwrap();
    message(&mut worker, 1, "set");
    message(&mut worker, 2, "missing");
    assert_eq!(
        host.responses.take(),
        [
            json!({"id": 1, "value": 0}),
            json!({"id": 2, "value": ["Unknown tab", "undefined"]}),
        ]
    );
}

#[test]
fn storage_replies_and_changes_reach_the_worker_between_turns() {
    let source = "
        let last;
        function changed(delta, area) {
            last = [area, delta.theme.newValue];
            chrome.storage.onChanged.removeListener(changed);
        }
        chrome.storage.onChanged.addListener(changed);
        chrome.runtime.onMessage.addListener(async () => {
            const item = await chrome.storage.local.get('theme');
            return [item.theme, last];
        });";
    let (mut worker, host) = start(
        &[("worker.js", source)],
        false,
        json!({"permissions": ["storage"]}),
    )
    .unwrap();
    message(&mut worker, 1, "theme");
    assert!(host.responses.borrow().is_empty());
    worker
        .dispatch("changed", r#"{"theme":{"newValue":"blue"}}"#)
        .unwrap();
    host.read
        .take()
        .unwrap()
        .send(Ok(r#"{"theme":"blue"}"#.into()));
    worker.pump().unwrap();
    assert_eq!(host.subscriptions.take(), [true, false]);
    assert_eq!(
        host.responses.take(),
        [json!({"id": 1, "value": ["blue", ["local", "blue"]]})]
    );
}

#[test]
fn sync_reads_and_notifications_stay_separate_from_local_storage() {
    let code = "
        const all = [], local = [], sync = [];
        chrome.storage.onChanged.addListener((delta, area) => all.push([area, delta.theme.newValue]));
        chrome.storage.local.onChanged.addListener(delta => local.push(delta.theme.newValue));
        chrome.storage.sync.onChanged.addListener(delta => sync.push(delta.theme.newValue));
        chrome.runtime.onMessage.addListener(async () => {
            const item = await chrome.storage.sync.get('theme');
            return [item.theme, all, local, sync];
        });";
    let (mut worker, host) = start(
        &[("worker.js", code)],
        false,
        json!({"permissions": ["storage"]}),
    )
    .unwrap();
    worker
        .dispatch("changed", r#"{"theme":{"newValue":"blue"}}"#)
        .unwrap();
    worker
        .dispatch(
            "changed",
            r#"{"area":"sync","changes":{"theme":{"newValue":"amber"}}}"#,
        )
        .unwrap();
    message(&mut worker, 1, "theme");
    assert_eq!(host.subscriptions.take(), [true]);
    assert_eq!(
        host.responses.take(),
        [json!({"id": 1, "value": [
            "amber", [["local", "blue"], ["sync", "amber"]], ["blue"], ["amber"]
        ]})]
    );
}

#[test]
fn returning_true_keeps_a_message_open_for_a_timer() {
    let (mut worker, host) = classic(
        "chrome.runtime.onMessage.addListener((m, s, reply) => {
             setTimeout(() => reply(m), 8);
             return true;
         });",
    );
    message(&mut worker, 1, "ready");
    let deadline = Instant::now() + Duration::from_secs(2);
    while host.responses.borrow().is_empty() {
        assert!(Instant::now() < deadline, "timer did not fire");
        let delay = worker.next_delay().expect("pending timer");
        std::thread::sleep(delay.clamp(Duration::from_millis(1), Duration::from_millis(10)));
        worker.pump().unwrap();
    }
    assert_eq!(host.responses.take(), [json!({"id": 1, "value": "ready"})]);
}

#[test]
fn permissions_use_host_answers_and_dispatch_changes_without_storage() {
    let (mut worker, host) = classic(
        "const api = chrome.permissions;
         const changes = [];
         function added(value) { changes.push(value); api.onAdded.removeListener(added); }
         api.onAdded.addListener(added);
         api.onRemoved.addListener(({origins}) => changes.push(origins));
         chrome.runtime.onMessage.addListener((message, sender, reply) => {
             const origins = ['https://example.org/*'];
             if (message === 'request') {
                 api.request({origins}, () => reply(chrome.runtime.lastError.message));
                 return true;
             }
             let invalid = 0;
             for (const bad of [null, [], {permissions: [1]}, {origins: 'bad'}, {unexpected: []}]) {
                 try { api.contains(bad); } catch (e) { if (e instanceof TypeError) invalid++; }
             }
             const check = api.contains({origins});
             const remove = api.remove({origins});
             origins[0] = 'https://other.example/*';
             return Promise.all([api.getAll(), check, remove, changes, invalid,
                 api.onAdded.hasListeners(), typeof chrome.runtime.lastError]);
         });",
    );
    let origin = "https://example.org/*";
    let access = json!({"origins": [origin], "permissions": []});
    for name in [
        "permissions.added",
        "permissions.added",
        "permissions.removed",
    ] {
        worker.dispatch(name, &access.to_string()).unwrap();
    }
    message(&mut worker, 1, "request");
    message(&mut worker, 2, "query");
    let responses = host.responses.borrow();
    assert_eq!(responses[0]["value"], "User gesture required");
    assert_eq!(
        responses[1]["value"],
        json!([
            access,
            true,
            true,
            [access, [origin]],
            5,
            false,
            "undefined"
        ])
    );
}

#[test]
fn privacy_settings_tell_what_the_browser_fills_in_only_with_permission() {
    let code = r#"
        chrome.runtime.onMessage.addListener(async () => {
            if (!chrome.privacy) return typeof browser.privacy;
            const names=["autofillAddressEnabled","autofillCreditCardEnabled","passwordSavingEnabled"];
            const results=[];
            for(const name of names){
                const setting=browser.privacy.services[name];
                const value=await setting.get({});
                const details=await new Promise(resolve=>setting.get({incognito:false},resolve));
                const denied=await setting.set({value:true}).then(()=>false,()=>true);
                const failed=await new Promise(resolve=>setting.clear({},()=>resolve(!!chrome.runtime.lastError)));
                const listener=()=>{};
                setting.onChange.addListener(listener);
                const added=setting.onChange.hasListener(listener);
                setting.onChange.removeListener(listener);
                let missing=false;
                try{setting.get()}catch(e){missing=e instanceof TypeError}
                results.push([value.value,details.levelOfControl,denied,failed,added,setting.onChange.hasListeners(),missing]);
            }
            return results;
        });
    "#;
    for allowed in [false, true] {
        let permissions = if allowed {
            json!(["privacy"])
        } else {
            json!([])
        };
        let (mut worker, host) = start(
            &[("worker.js", code)],
            false,
            json!({"permissions":permissions}),
        )
        .unwrap();
        message(&mut worker, 1, "read");
        let value =
            if allowed {
                json!([false, false, true].map(|value| {
                    json!([value, "not_controllable", true, true, true, false, true])
                }))
            } else {
                json!("undefined")
            };
        assert_eq!(host.responses.take(), [json!({"id":1,"value":value})]);
    }
}

#[test]
fn workers_share_extension_namespaces_and_only_get_declared_alarms() {
    let (mut worker,host)=classic(
        "browser.runtime.onMessage.addListener((_, __, reply) => reply([
          browser !== chrome, browser.runtime === chrome.runtime, browser.commands === chrome.commands,
          typeof browser.alarms, typeof chrome.alarms, typeof window
        ]));"
    );
    message(&mut worker, 1, "inspect");
    assert_eq!(
        host.responses.borrow()[0]["value"],
        json!([true, true, true, "undefined", "undefined", "undefined"])
    );
}

#[test]
fn alarms_accept_both_call_styles_and_validate_inputs_before_dispatch() {
    let (mut worker, host) = start(
        &[("worker.js",
        "const calls = [];
         const api = browser.alarms;
         function collect(alarm) { calls.push(alarm); api.onAlarm.removeListener(collect); }
         chrome.alarms.onAlarm.addListener(collect);
         browser.runtime.onMessage.addListener((msg, sender, reply) => {
             if (msg === 'create') {
                 const info = { delayInMinutes: 2, persistAcrossSessions: false };
                 api.create('reload', info, (...args) => reply(args.length));
                 info.delayInMinutes = 3;
                 return true;
             }
             if (msg === 'error') {
                 api.create({}, () => reply(chrome.runtime.lastError.message));
                 return true;
             }
             if (msg === 'get') {
                 api.get((...args) => reply([args.length, typeof browser.runtime.lastError]));
                 return true;
             }
             let invalid = 0;
             for (const bad of [false, [], 42, null, {when: Infinity}, {delayInMinutes: '2'},
                        {name: 0}, {unknown: 1}, {periodInMinutes: NaN}, {persistAcrossSessions: 1}]) {
                 try { api.create(bad); } catch (e) { if (e instanceof TypeError) invalid++; }
             }
             return Promise.all([api === chrome.alarms, calls, api.onAlarm.hasListeners(),
                                 invalid, api.clear('reload'), api.get().then(v => typeof v)]);
         });")],
        false, json!({"permissions":["alarms"]})
    ).unwrap();
    message(&mut worker, 1, "create");
    let alarm = json!({"name":"reload","scheduledTime":5,"persistAcrossSessions":false});
    for _ in 0..2 {
        worker.dispatch("alarm", &alarm.to_string()).unwrap();
    }
    message(&mut worker, 2, "error");
    message(&mut worker, 3, "get");
    message(&mut worker, 4, "check");
    let responses = host.responses.borrow();
    assert_eq!(responses[0]["value"], 0);
    assert_eq!(responses[1]["value"], "Missing time");
    assert_eq!(responses[2]["value"], json!([0, "undefined"]));
    assert_eq!(
        responses[3]["value"],
        json!([true, [alarm], false, 10, true, "undefined"])
    );
}

#[test]
fn extension_channels_deliver_structured_clones_only_to_open_peers() {
    let (mut sender, source) = classic(
        r#"
        const channel = new BroadcastChannel('tools');
        const record = { tags: new Set(['one']), value: new Uint8Array([9,7]), date: new Date(504) };
        record.loop=record;
        channel.postMessage(record);
        record.tags.clear();
        channel.close();
    "#,
    );
    sender.pump().unwrap();
    let packets = source.broadcasts.take();
    assert_eq!(packets.len(), 1);
    let (mut receiver, host) = classic(
        r#"
        const seen=[];
        const a=new BroadcastChannel('tools'), b=new BroadcastChannel('tools');
        const c=new BroadcastChannel('other');
        const closed=new BroadcastChannel('tools');
        a.onmessage=({data, origin})=>{
            seen.push(origin,data.loop===data,data.value[1],data.tags.has('one'),data.date.getTime());
            data.tags.clear();
        };
        b.onmessage=e=>seen.push(e.data.tags.size);
        c.onmessage=closed.onmessage=()=>seen.push('leaked');
        closed.close();
        chrome.runtime.onMessage.addListener((_,sender,respond)=>respond(seen));
    "#,
    );
    receiver
        .dispatch("extension.broadcast", &packets[0])
        .unwrap();
    message(&mut receiver, 1, "read");
    assert_eq!(
        host.responses.take(),
        [json!({"id":1,"value":[format!("chrome-extension://{ID}"),true,7,true,504,1]})]
    );
    assert!(host.broadcasts.take().is_empty());
    assert!(receiver.dispatch("extension.broadcast", "////").is_err());
    assert!(
        receiver
            .dispatch("extension.broadcast", &(packets[0].clone() + "AAAA"))
            .is_err()
    );
}
