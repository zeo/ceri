use ceri_engine::{
    Browser, CommandCall, CommandReply, CommandRouter, EngineHost, ExtensionWorker,
    NavigationStatus, Size, png_from_rgba,
};
use serde_json::{Value, json};
use std::cell::RefCell;
use std::rc::Rc;

const ID: &str = "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa";
const ENTRY: &str = "ui/popup.html";
const SIZE: Size = Size {
    width: 80.0,
    height: 64.0,
};
const WORKER: &str = "
    chrome.runtime.onMessage.addListener((message, sender) => {
        return Promise.resolve({count: message.count + 1, source: sender.url});
    });";

#[derive(Default)]
struct Router {
    request: RefCell<Option<(Value, CommandReply)>>,
    response: RefCell<Option<Value>>,
    subscriptions: RefCell<Vec<bool>>,
    access: RefCell<Vec<Value>>,
}

impl CommandRouter for Router {
    fn invoke(&self, call: CommandCall, reply: CommandReply) {
        assert_eq!(call.window, ID);
        assert_eq!(call.origin, format!("chrome-extension://{ID}"));
        let arg: Value = serde_json::from_str(&call.payload).unwrap();
        match call.command.as_str() {
            "sendMessage" | "tabs.sendMessage" => {
                assert!(self.request.replace(Some((arg, reply))).is_none())
            }
            "get" | "sync.get" | "session.get" => {
                assert_eq!(arg, "theme");
                let color = match call.command.as_str() {
                    "get" => "red",
                    "sync.get" => "blue",
                    _ => "gold",
                };
                reply.send(Ok(json!({"theme": color}).to_string()));
            }
            "local.setAccessLevel" | "sync.setAccessLevel" | "session.setAccessLevel" => {
                self.access.borrow_mut().push(json!([call.command, arg]));
                reply.send(Ok("null".into()));
            }
            "permissions.contains" | "permissions.request" => {
                assert_eq!(arg, json!({"origins": ["https://app.example/*"]}));
                reply.send(Ok((call.command == "permissions.request").to_string()));
            }
            "tabs.create" => {
                assert_eq!(arg, json!({"active":false,"openerTabId":7}));
                reply.send(Ok(json!({"id":8}).to_string()));
            }
            "tabs.update" => {
                assert_eq!(arg, json!({"tabId":8,"active":true}));
                reply.send(Ok(json!({"id":8,"active":true}).to_string()));
            }
            "tabs.remove" => {
                assert_eq!(arg, json!([8]));
                reply.send(Ok("null".into()));
            }
            "tabs.reload" => {
                assert_eq!(arg, json!({"tabId":7,"bypassCache":true}));
                reply.send(Ok("null".into()));
            }
            "tabs.query" => {
                assert_eq!(arg, json!({"active":true,"lastFocusedWindow":true}));
                reply.send(Ok(json!([{"id":7}]).to_string()));
            }
            "tabs.getCurrent" => {
                assert!(arg.is_null());
                reply.send(Ok("null".into()));
            }
            "action.getUserSettings" => {
                assert!(arg.is_null());
                reply.send(Ok(json!({"isOnToolbar":false}).to_string()));
            }
            "action.setBadgeText" => {
                assert_eq!(arg, json!({"text":"READY"}));
                reply.send(Ok("null".into()));
            }
            "alarms.create" => {
                assert_eq!(arg, json!({"info":{"name":"check","when":4000}}));
                reply.send(Ok("null".into()));
            }
            "alarms.getAll" => {
                assert!(arg.is_null());
                reply.send(Ok(
                    r#"[{"name":"check","scheduledTime":4000,"persistAcrossSessions":true}]"#
                        .into(),
                ));
            }
            "network.fetch" => reply.send(Err("No network provider".into())),
            name => panic!("unexpected popup command {name}"),
        }
    }

    fn event(&self, window: &str, name: &str, payload: &str) {
        assert_eq!(window, ID);
        match name {
            "tabs.watch" => {
                let names: Value = serde_json::from_str(payload).unwrap();
                assert_eq!(names, json!(["onUpdated"]));
            }
            "changed" => self
                .subscriptions
                .borrow_mut()
                .push(serde_json::from_str(payload).unwrap()),
            "response" => {
                let response = serde_json::from_str(payload).unwrap();
                assert!(self.response.replace(Some(response)).is_none());
            }
            _ => panic!("unexpected popup event {name}"),
        }
    }
}

fn manifest() -> Value {
    json!({
        "name": "Palette",
        "version": "1",
        "manifest_version": 3,
        "action": {"default_popup": ENTRY}
    })
}

fn open(manifest: Value, html: &str, source: &str) -> (EngineHost, Rc<Router>) {
    let files = [
        (
            ENTRY.into(),
            format!("{html}<script src='popup.js'></script>").into_bytes(),
        ),
        ("ui/popup.js".into(), source.as_bytes().to_vec()),
        ("blocked.js".into(), b"window.foreignRan = true;".to_vec()),
        ("worker.js".into(), WORKER.as_bytes().to_vec()),
        (
            "style.css".into(),
            b"body{margin:0}img{display:block;width:12px;height:12px}".to_vec(),
        ),
        ("icon.png".into(), png_from_rgba(1, 1, &[10, 70, 180, 255])),
        ("theme.json".into(), br#"{"color":"blue"}"#.to_vec()),
    ]
    .into();
    let router = Rc::new(Router::default());
    let browser = Browser::extension_page(ID, manifest, ENTRY, files, router.clone()).unwrap();
    let mut host = EngineHost::new(browser, SIZE);
    assert_eq!(
        host.navigate(&format!("chrome-extension://{ID}/{ENTRY}"))
            .unwrap(),
        NavigationStatus::Loaded
    );
    host.browser_mut().advance_time(16).unwrap();
    host.browser_mut().pump().unwrap();
    (host, router)
}

#[test]
fn extension_views_filter_by_kind_window_and_tab() {
    for id in [None, Some(27)] {
        let files = [(ENTRY.into(), b"<body>".to_vec())].into();
        let browser = Browser::extension_view(
            ID,
            manifest(),
            Default::default(),
            ENTRY,
            files,
            Rc::new(Router::default()),
            id,
        )
        .unwrap();
        let mut host = EngineHost::new(browser, SIZE);
        host.navigate(&format!("chrome-extension://{ID}/{ENTRY}"))
            .unwrap();
        let result = host
            .browser_mut()
            .evaluate_script(
                r#"(() => {
            const api=browser.extension;
            const size = filter=>api.getViews(filter).length;
            let invalid=0;
            for (const data of [{extra:true},{tabId:"7"},{windowId:3.5},{type:"background"}]) {
                try { size(data); } catch(e) { if(e instanceof TypeError)++invalid; }
            }
            return [api===chrome.extension, api.inIncognitoContext, api.getViews()[0]===window,
                size(null),size({windowId:1}),size({windowId:-1}),size({windowId:-2}),
                size({tabId:-1}),size({tabId:0}),invalid,
                size({type:api.ViewType.POPUP}),size({type:"tab",tabId:27,windowId:1})
            ].join();
        })()"#,
            )
            .unwrap();
        let expected = if id.is_some() { "0,1" } else { "1,0" };
        assert_eq!(result, format!("true,false,true,1,1,1,0,1,0,4,{expected}"));
    }
}

#[test]
fn popup_languages_and_predefined_messages_work_without_a_catalog() {
    let (mut host, _) = open(
        manifest(),
        "<body>",
        "const api = browser.i18n;
         const message = api.getMessage;
         chrome.i18n.getAcceptLanguages(languages => {
             languages.pop();
             api.getAcceptLanguages().then(current => {
                 document.body.dataset.locale = [
                     message('@@extension_id'), api.getUILanguage(), message('@@UI_LOCALE'),
                     message('@@bidi_dir'), message('@@bidi_reversed_dir'),
                     message('@@bidi_start_edge'), message('@@bidi_end_edge'),
                     current, message('constructor'), message('__proto__')
                 ].join('|');
             });
         });",
    );
    assert_eq!(
        host.browser_mut()
            .evaluate_script("document.body.dataset.locale")
            .unwrap(),
        format!("{ID}|en-US|en_US|ltr|rtl|left|right|en-US,en||")
    );
}

#[test]
fn popup_loads_its_private_assets_relative_to_its_extension_origin() {
    let (mut host, _) = open(
        manifest(),
        "<link rel='stylesheet' href='../style.css'><body><img src='../icon.png'>",
        "const info = chrome.runtime.getManifest();
         info.name = 'Edited';
         const data = document.body.dataset;
         data.name = chrome.runtime.getManifest().name;
         data.id = chrome.runtime.id;
         data.icon = chrome.runtime.getURL('icon.png');
         fetch(chrome.runtime.getURL('theme.json'), {mode: 'same-origin'})
             .then(r => r.json()).then(theme => data.direct = theme.color);
         fetch('../theme.json').then(r => r.json()).then(theme => data.color = theme.color);",
    );
    let origin = format!("chrome-extension://{ID}");
    assert_eq!(
        host.browser_mut()
            .evaluate_script(
                "const img = document.querySelector('img');
                 [location.origin, location.href, data.id, data.name, data.color, data.direct,
                  data.icon, img.currentSrc, img.naturalWidth, img.offsetWidth].join('|')"
            )
            .unwrap(),
        format!(
            "{origin}|{origin}/{ENTRY}|{ID}|Palette|blue|blue|{origin}/icon.png|{origin}/icon.png|1|12"
        )
    );
    let canvas = host.browser().paint(SIZE).unwrap();
    let pixel = ((6 * canvas.width() + 6) * 4) as usize;
    assert_eq!(&canvas.rgba_pixels()[pixel..pixel + 4], &[10, 70, 180, 255]);
}

#[test]
fn popup_image_policy_applies_to_packaged_images_and_backgrounds() {
    for (policy, width, color) in [
        ("img-src 'self'", "1", [10, 70, 180, 255]),
        ("img-src 'none'", "0", [255, 255, 255, 255]),
    ] {
        let mut settings = manifest();
        settings["content_security_policy"] = json!({"extension_pages": policy});
        let (mut host, _) = open(
            settings,
            "<style>body{margin:0}div{width:12px;height:12px;background:white}</style>
             <div></div><img src='../icon.png'>",
            "document.querySelector('div').style.backgroundImage =
                 'url(' + chrome.runtime.getURL('icon.png?background') + ')';",
        );
        assert_eq!(
            host.browser_mut()
                .evaluate_script("document.querySelector('img').naturalWidth")
                .unwrap(),
            width,
            "{policy}"
        );
        let canvas = host.browser().paint(SIZE).unwrap();
        let pixel = ((6 * canvas.width() + 6) * 4) as usize;
        assert_eq!(&canvas.rgba_pixels()[pixel..pixel + 4], &color, "{policy}");
    }
}

#[test]
fn popup_storage_checks_permissions_and_routes_changes_by_area() {
    let mut enabled = manifest();
    enabled["permissions"] = json!(["storage"]);
    let (mut host, router) = open(
        enabled,
        "<body>",
        "const data = document.body.dataset;
         chrome.storage.local.get('theme', result => data.local = result.theme);
         chrome.storage.sync.get('theme').then(result => data.sync = result.theme);
         chrome.storage.session.get('theme').then(result => data.session = result.theme);
         function changed(delta, area) {
             data.change = area + ':' + delta.theme.newValue;
             chrome.storage.onChanged.removeListener(changed);
         }
         chrome.storage.onChanged.addListener(changed);
         chrome.runtime.sendMessage('ping').catch(() => data.worker = 'absent');",
    );
    let browser = host.browser_mut();
    browser
        .emit_event(
            "changed",
            r#"{"area":"sync","changes":{"theme":{"newValue":"green"}}}"#,
        )
        .unwrap();
    assert_eq!(router.subscriptions.take(), [true, false]);
    let (message, reply) = router.request.take().expect("query other extension pages");
    assert_eq!(message, "ping");
    reply.send(Err(
        "Could not establish connection. Receiving end does not exist.".into(),
    ));
    browser.pump().unwrap();
    assert_eq!(
        browser
            .evaluate_script(
                "[data.local, data.sync, data.session, data.change, data.worker, typeof window.ceri].join()"
            )
            .unwrap(),
        "red,blue,gold,sync:green,absent,undefined"
    );
}

#[test]
fn popup_routes_access_levels_by_area_and_rejects_invalid_values_before_dispatch() {
    let mut enabled = manifest();
    enabled["permissions"] = json!(["storage"]);
    let (mut host, router) = open(
        enabled,
        "<body>",
        "const data = document.body.dataset;
         const {local, sync, session, AccessLevel} = chrome.storage;
         const restricted = {accessLevel: AccessLevel.TRUSTED_CONTEXTS};
         const shared = {accessLevel: AccessLevel.TRUSTED_AND_UNTRUSTED_CONTEXTS};
         local.setAccessLevel(restricted).then(result => data.local = typeof result);
         sync.setAccessLevel(restricted, function() { data.sync = arguments.length; });
         session.setAccessLevel(shared).then(result => data.session = typeof result);
         try { session.setAccessLevel({accessLevel: 'PUBLIC'}); }
         catch (error) { data.invalid = error.name; }",
    );
    assert_eq!(
        Value::Array(router.access.take()),
        json!([
            ["local.setAccessLevel", {"accessLevel": "TRUSTED_CONTEXTS"}],
            ["sync.setAccessLevel", {"accessLevel": "TRUSTED_CONTEXTS"}],
            ["session.setAccessLevel", {"accessLevel": "TRUSTED_AND_UNTRUSTED_CONTEXTS"}]
        ])
    );
    assert_eq!(
        host.browser_mut()
            .evaluate_script("[data.local, data.sync, data.session, data.invalid].join()")
            .unwrap(),
        "undefined,0,undefined,TypeError"
    );
}

#[test]
fn popup_messaging_reaches_its_worker_without_storage_access() {
    let mut enabled = manifest();
    enabled["background"] = json!({"service_worker": "worker.js"});
    let (mut host, router) = open(
        enabled.clone(),
        "<body>",
        "chrome.runtime.sendMessage({count: 6}).then(answer => {
             document.body.dataset.reply = answer.count + ':' + answer.source;
         });",
    );
    let (message, reply) = router.request.take().expect("popup message");
    let mut worker = ExtensionWorker::new(
        ID,
        &enabled,
        "worker.js",
        false,
        [("worker.js".into(), WORKER.into())].into(),
        router.clone(),
    )
    .unwrap();
    let url = format!("chrome-extension://{ID}/{ENTRY}");
    let request = json!({"id": 1, "message": message, "sender": {"id": ID, "url": url}});
    worker.dispatch("message", &request.to_string()).unwrap();
    worker.pump().unwrap();
    let response = router.response.take().expect("worker reply");
    assert_eq!(response["id"], 1);
    reply.send(Ok(response.to_string()));
    host.browser_mut().pump().unwrap();
    assert_eq!(
        host.browser_mut()
            .evaluate_script(
                "[document.body.dataset.reply, typeof chrome.storage, typeof window.ceri].join('|')"
            )
            .unwrap(),
        format!("7:{url}|undefined|undefined")
    );
}

#[test]
fn a_popup_needs_both_manifest_and_document_permission_to_run_wasm() {
    let code = r#"
        let result = typeof window.WebAssembly;
        if (typeof WebAssembly !== 'undefined') {
            const module = new WebAssembly.Module(new Uint8Array([0,97,115,109,1,0,0,0]));
            result = new WebAssembly.Instance(module) instanceof WebAssembly.Instance;
        }
        try { eval('42'); } catch (e) { result += ':' + e.name; }
        document.body.dataset.result = result;
    "#;
    for (allow, meta, expected) in [
        (false, "", "undefined:EvalError"),
        (true, "", "true:EvalError"),
        (
            true,
            r#"<meta http-equiv="Content-Security-Policy" content="script-src 'self'">"#,
            "undefined:EvalError",
        ),
    ] {
        let mut settings = manifest();
        if allow {
            settings["content_security_policy"] =
                json!({"extension_pages":"script-src 'self' 'wasm-unsafe-eval'"});
        }
        let (mut host, _) = open(settings, &format!("{meta}<body>"), code);
        assert_eq!(
            host.browser_mut()
                .evaluate_script("document.body.dataset.result")
                .unwrap(),
            expected
        );
    }
}

#[test]
fn packaged_scripts_cannot_run_inline_code_or_start_other_workers() {
    let (mut host, _) = open(
        manifest(),
        r#"<body>
            <script>window.inlineRan = true</script>
            <script src="https://example.invalid/blocked.js"></script>
            <script src="chrome-extension://bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb/blocked.js"></script>
            <script src="data:text/javascript,window.foreignRan=true"></script>
            <button onclick="window.handlerRan = true">Click</button>
            <a href="javascript:window.linkRan=true">Link</a>"#,
        "document.querySelector('button').click();
         document.querySelector('a').click();
         const blocked = fn => { try { fn(); return false; } catch { return true; } };
         document.body.dataset.denied = [blocked(() => eval('1')), blocked(() => new Function('')),
             blocked(() => new Worker('../worker.js'))].join();",
    );
    assert_eq!(
        host.browser_mut().evaluate_script(
            "const leaks = ['inlineRan', 'handlerRan', 'linkRan', 'foreignRan', 'ceri']
                .filter(name => typeof window[name] !== 'undefined');
             [document.body.dataset.denied, leaks.join(), typeof chrome.action, typeof chrome.commands].join('|')"
        ).unwrap(),
        "true,true,true||object|undefined"
    );
}

#[test]
fn popup_rejects_foreign_fetches_and_navigation_without_losing_its_document() {
    let (mut host, _) = open(
        manifest(),
        "<body>",
        "const addresses = ['file:///private/theme.json', 'https://example.invalid/theme.json',
             'chrome-extension://bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb/theme.json'];
         Promise.all(addresses.map(url => fetch(url).then(() => false, () => true)))
             .then(results => document.body.dataset.blocked = results.join());",
    );
    let browser = host.browser_mut();
    let page = browser.document().unwrap();
    for target in [
        "file:///private/popup.html",
        "https://example.invalid/",
        "chrome-extension://bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb/ui/popup.html",
    ] {
        assert!(browser.navigate(target).is_err(), "{target}");
        assert!(Rc::ptr_eq(&page, &browser.document().unwrap()));
    }
    assert_eq!(
        browser
            .evaluate_script("document.body.dataset.blocked")
            .unwrap(),
        "true,true,true"
    );
}

#[test]
fn popups_can_query_the_active_tab_but_have_no_tab_of_their_own() {
    let (mut host, _) = open(
        manifest(),
        "<body>",
        "const d = document.body.dataset;
         chrome.tabs.query({active:true, lastFocusedWindow:true}, tabs => d.active = tabs[0].id);
         browser.tabs.getCurrent().then(tab => d.current = typeof tab);",
    );
    host.browser_mut().pump().unwrap();
    assert_eq!(
        host.browser_mut()
            .evaluate_script("[d.active,d.current,browser.tabs === chrome.tabs].join()")
            .unwrap(),
        "7,undefined,true"
    );
}

#[test]
fn popup_messages_can_reach_a_tab_without_a_background_worker() {
    let (mut host, router) = open(
        manifest(),
        "<body>",
        "browser.tabs.sendMessage(9, 'theme', {frameId:0}, value => {
             document.body.dataset.reply = value;
         });",
    );
    let (message, reply) = router.request.take().expect("tab message");
    assert_eq!(message, json!({"tabId":9, "message":"theme", "frameId":0}));
    reply.send(Ok(json!({"value":"dark"}).to_string()));
    host.browser_mut().pump().unwrap();
    assert_eq!(
        host.browser_mut()
            .evaluate_script("document.body.dataset.reply")
            .unwrap(),
        "dark"
    );
}

#[test]
fn a_popup_can_manage_tabs_without_a_worker() {
    let (mut host, _) = open(
        manifest(),
        "<body>",
        "chrome.tabs.create({active:false, openerTabId:7}, tab => {
             browser.tabs.update(tab.id, {active:true}).then(active => {
                 if (active.active) chrome.tabs.remove(active.id, (...args) => {
                     document.body.dataset.closed = args.length;
                 });
             });
         });",
    );
    host.browser_mut().pump().unwrap();
    assert_eq!(
        host.browser_mut()
            .evaluate_script("document.body.dataset.closed")
            .unwrap(),
        "0"
    );
}

#[test]
fn popups_can_reload_a_tab_and_follow_its_changes() {
    let (mut host, _) = open(
        manifest(),
        "<body>",
        "const d = document.body.dataset;
         chrome.tabs.onUpdated.addListener((id, change, tab) => d.page = [id, change.title, tab.url].join());
         browser.tabs.reload(7, {bypassCache:true}).then(() => d.sent = true);",
    );
    host.emit_event(
        "tabs",
        r#"["onUpdated",7,{"title":"Notes"},{"url":"https://site.test/"}]"#,
    )
    .unwrap();
    host.browser_mut().pump().unwrap();
    assert_eq!(
        host.browser_mut()
            .evaluate_script("[d.sent, d.page].join()")
            .unwrap(),
        "true,7,Notes,https://site.test/"
    );
}

#[test]
fn action_settings_and_badge_methods_are_shared_with_popups() {
    let (mut host, _) = open(
        manifest(),
        "<body>",
        "const d = document.body.dataset;
         chrome.action.getUserSettings(s => d.pinned = s.isOnToolbar);
         browser.action.onUserSettingsChanged.addListener(s => d.newPin = s.isOnToolbar);
         browser.action.setBadgeText({text:'READY'}).then(() => d.sent = true);",
    );
    host.emit_event("action.settings", r#"{"isOnToolbar":true}"#)
        .unwrap();
    host.browser_mut().pump().unwrap();
    assert_eq!(host.browser_mut().evaluate_script(
        "[document.body.dataset.pinned,document.body.dataset.newPin,document.body.dataset.sent,
          browser.action === chrome.action,typeof window.ceri].join('|')").unwrap(),
        "false|true|true|true|undefined");
}

#[test]
fn standalone_popups_can_check_and_request_site_access() {
    let (mut host, _) = open(
        manifest(),
        "<body>",
        "const api = chrome.permissions;
         api.onAdded.addListener(({origins}) => document.body.dataset.added = origins.join());
         async function grant() {
             const origins = ['https://app.example/*'];
             return await api.contains({origins}) || api.request({origins});
         }
         grant().then(value => document.body.dataset.ok = value);",
    );
    host.emit_event(
        "permissions.added",
        r#"{"origins":["https://app.example/*"]}"#,
    )
    .unwrap();
    host.browser_mut().pump().unwrap();
    assert_eq!(
        host.browser_mut()
            .evaluate_script(
                "const result = document.body.dataset;
             [result.ok, result.added, typeof window.ceri, typeof chrome.storage].join('|')"
            )
            .unwrap(),
        "true|https://app.example/*|undefined|undefined"
    );
}

#[test]
fn standalone_popups_share_alarms_and_respect_manifest_permissions() {
    let (mut plain, _) = open(manifest(), "<body>", "");
    assert_eq!(plain.browser_mut().evaluate_script(
        "[typeof browser.alarms, typeof chrome.alarms, browser.runtime === chrome.runtime].join()"
    ).unwrap(),"undefined,undefined,true");
    let mut enabled = manifest();
    enabled["permissions"] = json!(["storage", "alarms"]);
    let (mut host, _) = open(
        enabled,
        "<body>",
        "const d = document.body.dataset;
         chrome.alarms.onAlarm.addListener(alarm => d.name = alarm.name);
         browser.alarms.create({name:'check',when:4000})
            .then(() => browser.alarms.getAll()).then(items => d.time = items[0].scheduledTime);",
    );
    host.emit_event(
        "alarm",
        r#"{"name":"check","scheduledTime":4000,"persistAcrossSessions":true}"#,
    )
    .unwrap();
    host.browser_mut().pump().unwrap();
    assert_eq!(host.browser_mut().evaluate_script(
        "[d.time,d.name,browser.storage === chrome.storage,browser.alarms === chrome.alarms].join()"
    ).unwrap(),"4000,check,true,true");
}
