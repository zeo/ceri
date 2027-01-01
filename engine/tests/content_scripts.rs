use ceri_engine::{
    AppUrl, Browser, CommandCall, CommandReply, CommandRouter, ContentScript, ContentScripts,
    NavigationError, NavigationStatus, OpenIn, Resource, ResourceBundle, ResourceProvider,
    ScriptInjection, ScriptTiming, Size, png_from_rgba,
};
use std::cell::Cell;
use std::rc::Rc;
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};

struct Site(&'static str);

impl ResourceProvider for Site {
    fn provide(&self, url: &AppUrl) -> Result<Option<Resource>, NavigationError> {
        let html = match url.path() {
            "/" => self.0,
            "/next" => "<p>second page</p>",
            _ => panic!("unexpected site request for {url}"),
        };
        Ok(Some(Resource::new("text/html", html.as_bytes())))
    }
}

const PACKAGE: &str = "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa";

struct Scripts {
    revision: AtomicU64,
    entries: fn(u64) -> Vec<ContentScript>,
}

impl ContentScripts for Scripts {
    fn frame_manifest(&self, frame: &ceri_engine::ExtensionFrame) -> Option<serde_json::Value> {
        assert!(frame.frame_id > 0);
        assert_eq!(frame.entry.path(), "/box/page.html");
        let mut manifest =
            self.injection_manifest(frame.entry.host(), &frame.document, frame.revision)?;
        if frame.entry.to_string().ends_with("?locked") {
            manifest["content_security_policy"] =
                serde_json::json!({"extension_pages": "frame-ancestors 'self'"});
        }
        Some(manifest)
    }

    fn frame_resource(
        &self,
        frame: &ceri_engine::ExtensionFrame,
        url: &AppUrl,
    ) -> Option<Resource> {
        assert_eq!(url.origin(), frame.entry.origin());
        match url.path() {
            "/box/skin.css" => Some(Resource::new("text/css", b"body { padding-top: 19px }")),
            "/private.js" => Some(Resource::new("text/javascript", br#"
                addEventListener('message', e => {
                    if (e.source === parent && e.origin === 'https://example.test') {
                        parent.postMessage({report: [e.data.text,chrome.runtime.id,location.search,
                            typeof notPermitted, typeof chrome.tabs, getComputedStyle(document.body).paddingTop].join(',')}, e.origin);
                    }
                }, {once:true});
            "#)),
            _ => None,
        }
    }

    fn injection_manifest(
        &self,
        id: &str,
        url: &AppUrl,
        revision: u64,
    ) -> Option<serde_json::Value> {
        (revision == self.revision() && id == PACKAGE && url.path() == "/")
            .then(|| serde_json::json!({"manifest_version":3, "name":"Test", "version":"1"}))
    }

    fn messages(&self, id: &str, revision: u64) -> std::collections::BTreeMap<String, String> {
        [("name".into(), format!("{id} {revision}"))].into()
    }

    fn for_page(&self, url: &AppUrl) -> (u64, Vec<ContentScript>) {
        let revision = self.revision();
        let entries = if url.path() == "/" {
            (self.entries)(revision)
        } else {
            Vec::new()
        };
        (revision, entries)
    }

    fn revision(&self) -> u64 {
        self.revision.load(Ordering::Relaxed)
    }

    fn resource(&self, document: &AppUrl, revision: u64, address: &str) -> Option<Resource> {
        assert_eq!(document.to_string(), "https://example.test/");
        if revision != 1 || revision != self.revision() {
            return None;
        }
        let path = address.strip_prefix(&format!("chrome-extension://{PACKAGE}/"))?;
        match path {
            "cards/first%20theme.json?tag=blue%20sky" => Some(Resource::new(
                "application/json",
                br#"{"theme":"blue"}"#.to_vec(),
            )),
            "box/page.html?tab=7" | "box/page.html?locked" => Some(Resource::new(
                "text/html",
                br#"<link rel="stylesheet" href="skin.css"><body>
                <script>window.notPermitted = true</script><script src="/private.js"></script>"#,
            )),
            "box/readme.txt" => Some(Resource::new(
                "text/plain",
                b"<script>parent.postMessage('bad','*')</script>",
            )),
            "icon.png" | "tile.png" => {
                let pixel = if path == "icon.png" {
                    [0, 0, 255, 255]
                } else {
                    [255, 0, 0, 255]
                };
                Some(Resource::new("image/png", png_from_rgba(1, 1, &pixel)))
            }
            _ => None,
        }
    }

    fn has_storage(&self, id: &str) -> bool {
        matches!(id, "settings" | "both" | "areas" | "legacy")
    }

    fn messaging(&self, id: &str) -> bool {
        matches!(id, "messenger" | "both")
    }

    fn storage(
        &self,
        id: &str,
        url: &AppUrl,
        revision: u64,
        changed: Arc<dyn Fn(String) + Send + Sync>,
    ) -> Option<Rc<dyn CommandRouter>> {
        if !self.has_storage(id) && !self.messaging(id) {
            return None;
        }
        assert_eq!(url.origin(), "https://example.test");
        assert_eq!(revision, self.revision());
        if matches!(id, "areas" | "legacy") {
            return Some(Rc::new(AreaRouter {
                watching: Cell::new(false),
                changed,
            }));
        }
        Some(Rc::new(Router {
            count: Cell::new(0),
            watching: Cell::new(false),
            changed,
        }))
    }
}

struct AreaRouter {
    watching: Cell<bool>,
    changed: Arc<dyn Fn(String) + Send + Sync>,
}

impl CommandRouter for AreaRouter {
    fn event(&self, _: &str, name: &str, payload: &str) {
        assert_eq!(name, "changed");
        let watch: bool = serde_json::from_str(payload).unwrap();
        assert_ne!(self.watching.replace(watch), watch);
    }

    fn invoke(&self, call: CommandCall, reply: CommandReply) {
        use serde_json::json;
        let arg: serde_json::Value = serde_json::from_str(&call.payload).unwrap();
        let (area, method) = match call.command.split_once('.') {
            Some((area @ ("sync" | "session"), method)) => (area, method),
            _ => ("local", call.command.as_str()),
        };
        let value = match method {
            "set" => {
                assert!(self.watching.get());
                let changes = json!({
                    "area": {"newValue": arg["area"]},
                    "changes": {"newValue": arg["changes"]},
                });
                let payload = if call.window == "legacy" {
                    changes
                } else {
                    json!({"area": area, "changes": changes})
                };
                (self.changed)(payload.to_string());
                json!(null)
            }
            "get" => {
                assert_eq!(arg, "name");
                json!({"name": area})
            }
            "getKeys" => {
                assert!(arg.is_null());
                json!(["name"])
            }
            "getBytesInUse" => {
                assert_eq!(arg, json!(["name"]));
                json!(area.len() + 6)
            }
            "remove" => {
                assert_eq!(arg, "name");
                json!(null)
            }
            "clear" => {
                assert!(arg.is_null());
                if area != "session" {
                    reply.send(Err(format!("{area} is read-only").into()));
                    return;
                }
                json!(null)
            }
            other => panic!("unexpected storage command {other}"),
        };
        reply.send(Ok(value.to_string()));
    }
}

struct Router {
    count: Cell<u64>,
    watching: Cell<bool>,
    changed: Arc<dyn Fn(String) + Send + Sync>,
}

impl CommandRouter for Router {
    fn event(&self, window: &str, name: &str, payload: &str) {
        assert!(matches!(window, "settings" | "both"));
        assert_eq!(name, "changed");
        let watch: bool = serde_json::from_str(payload).unwrap();
        assert_ne!(self.watching.replace(watch), watch);
    }

    fn invoke(&self, call: CommandCall, reply: CommandReply) {
        assert_eq!(call.origin, "https://example.test");
        let arg: serde_json::Value = serde_json::from_str(&call.payload).unwrap();
        if call.command == "sendMessage" {
            assert!(matches!(call.window.as_str(), "messenger" | "both"));
            let response = serde_json::json!({
                "value": {"id": call.window, "message": arg, "count": self.count.get()}
            });
            reply.send(Ok(response.to_string()));
            return;
        }
        assert!(matches!(call.window.as_str(), "settings" | "both"));
        match call.command.as_str() {
            "set" => {
                let count = arg["count"].as_u64().unwrap();
                let old = self.count.replace(count);
                let change = serde_json::json!({"count": {"oldValue": old, "newValue": count}});
                if self.watching.get() {
                    (self.changed)(change.to_string());
                }
                reply.send(Ok("null".into()));
            }
            "get" => {
                assert_eq!(arg, "count");
                reply.send(Ok(
                    serde_json::json!({"count": self.count.get()}).to_string()
                ));
            }
            "clear" => {
                assert!(arg.is_null());
                reply.send(Err("storage is read-only".into()));
            }
            "session.get" | "session.setAccessLevel" => {
                reply.send(Err("Requires a trusted context".into()));
            }
            other => panic!("unexpected storage command {other}"),
        }
    }
}

fn script(id: &str, timing: ScriptTiming, source: &str) -> ContentScript {
    ContentScript {
        extension_id: id.into(),
        manifest: serde_json::json!({"manifest_version": 3, "name": id, "version": "1.0"}),
        js: vec![source.into()],
        css: Vec::new(),
        timing,
        main_world: false,
    }
}

fn open(html: &'static str, entries: fn(u64) -> Vec<ContentScript>) -> (Browser, Arc<Scripts>) {
    let scripts = Arc::new(Scripts {
        revision: AtomicU64::new(1),
        entries,
    });
    let mut browser =
        Browser::with_resource_provider(ResourceBundle::default(), Rc::new(Site(html)))
            .with_web_mode(true)
            .with_content_scripts(scripts.clone());
    assert_eq!(
        browser.navigate("https://example.test/").unwrap(),
        NavigationStatus::Loaded
    );
    browser.advance_time(16).unwrap();
    (browser, scripts)
}

#[test]
fn secure_contexts_follow_the_page_in_scripts_frames_and_workers() {
    let scripts = Arc::new(Scripts {
        revision: AtomicU64::new(1),
        entries: |_| {
            vec![script(
                PACKAGE,
                ScriptTiming::End,
                "document.body.dataset.context = [isSecureContext, typeof crypto.subtle, typeof navigator.storage].join()",
            )]
        },
    });
    let site = Site(
        r#"<body><iframe></iframe><script>
        const worker = new Worker(URL.createObjectURL(new Blob(
            ["postMessage([isSecureContext, typeof crypto.subtle, typeof navigator.storage, typeof caches, typeof FileSystemSyncAccessHandle].join())"],
            {type: 'text/javascript'}
        )));
        worker.onmessage = event => window.report = event.data;
    </script>"#,
    );
    let mut browser = Browser::with_resource_provider(Default::default(), Rc::new(site))
        .with_web_mode(true)
        .with_content_scripts(scripts);
    for (url, secure) in [
        ("http://example.test/", false),
        ("https://example.test/", true),
        ("http://127.1/", true),
        ("http://dev.localhost:8787/", true),
    ] {
        browser.navigate(url).unwrap();
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
        while browser.evaluate_script("typeof report").unwrap() != "string" {
            assert!(
                std::time::Instant::now() < deadline,
                "{url} {:?}",
                browser.console_logs()
            );
            browser.pump().unwrap();
            browser.advance_time(16).unwrap();
            std::thread::sleep(std::time::Duration::from_millis(1));
        }
        let state = if secure {
            "true,object,object"
        } else {
            "false,undefined,undefined"
        };
        assert_eq!(
            browser
                .evaluate_script(
                    "[isSecureContext, typeof crypto.subtle, typeof navigator.storage].join()"
                )
                .unwrap(),
            state,
            "{url}"
        );
        assert_eq!(
            browser
                .evaluate_script("document.body.dataset.context")
                .unwrap(),
            state,
            "{url}"
        );
        assert_eq!(
            browser.evaluate_script("report").unwrap(),
            if secure {
                "true,object,object,object,function"
            } else {
                "false,undefined,undefined,undefined,undefined"
            },
            "{url}"
        );
        assert_eq!(
            browser
                .evaluate_script(
                    r#"(() => {
            const w = document.querySelector('iframe').contentWindow;
            return [w.isSecureContext, typeof w.crypto.subtle, typeof w.crypto.randomUUID,
                typeof w.crypto.getRandomValues, typeof w.FileSystemHandle].join();
        })()"#
                )
                .unwrap(),
            if secure {
                "true,object,function,function,function"
            } else {
                "false,undefined,undefined,function,undefined"
            },
            "{url}"
        );
        if !secure {
            assert_eq!(browser.evaluate_script(r#"(() => {
                const globals = 'AudioDecoder AudioEncoder AudioWorklet Cache CacheStorage Clipboard ClipboardItem cookieStore CookieStore CookieChangeEvent CryptoKey FileSystemDirectoryHandle FileSystemFileHandle FileSystemHandle FileSystemWritableFileStream GPU ImageDecoder Lock LockManager MediaDevices ServiceWorker ServiceWorkerContainer StorageManager SubtleCrypto VideoDecoder VideoEncoder WakeLock WakeLockSentinel caches getScreenDetails showDirectoryPicker showOpenFilePicker showSaveFilePicker';
                const members = 'clipboard gpu locks mediaDevices serviceWorker storage wakeLock';
                const visible = (object, names) => names.split(' ').filter(name => name in object || object[name] !== undefined);
                return [...visible(window, globals), ...visible(navigator, members),
                    ...visible(Navigator.prototype, members), ...visible(crypto, 'randomUUID subtle'),
                    ...visible(Crypto.prototype, 'randomUUID subtle'),
                    ...visible(Screen.prototype, 'isExtended onchange'),
                    ...visible(BaseAudioContext.prototype, 'audioWorklet'),
                    ...visible(document.querySelector('iframe').contentWindow.navigator, members),
                    ...Object.getOwnPropertyNames(window).filter(name => globals.split(' ').includes(name)),
                    typeof crypto.getRandomValues,
                    typeof navigator.permissions, typeof navigator.mediaCapabilities].join();
            })()"#).unwrap(), "function,object,object");
        }
    }
}

#[test]
fn unisolated_pages_reject_shared_memory_even_through_a_view() {
    let site = Site("<body><iframe></iframe>");
    let mut browser =
        Browser::with_resource_provider(Default::default(), Rc::new(site)).with_web_mode(true);
    for url in ["http://example.test/", "https://example.test/"] {
        browser.navigate(url).unwrap();
        assert_eq!(browser.evaluate_script(r#"(() => {
            const m = new WebAssembly.Memory({initial:1, maximum:1, shared:true});
            const w = document.querySelector('iframe').contentWindow;
            return [isSecureContext, crossOriginIsolated, typeof SharedArrayBuffer,
                'SharedArrayBuffer' in window, Object.getOwnPropertyNames(window).includes('SharedArrayBuffer'),
                typeof m.buffer.constructor, typeof Atomics, w.crossOriginIsolated, typeof w.SharedArrayBuffer].join();
        })()"#).unwrap(), format!("{},false,undefined,false,false,function,object,false,undefined",url.starts_with("https")), "{url}");
        assert_eq!(browser.evaluate_script(r#"(() => {
            const m = new WebAssembly.Memory({initial:1, maximum:1, shared:true});
            const c = new MessageChannel();
            const b = new BroadcastChannel('probe');
            const w = new Worker(URL.createObjectURL(new Blob(['onmessage=()=>{}'], {type:'text/javascript'})));
            const failed = [];
            for (const item of [m, m.buffer, new Uint8Array(m.buffer), new DataView(m.buffer), {nested:[m.buffer]}]) {
                for (const call of [() => structuredClone(item), () => c.port1.postMessage(item),
                    () => w.postMessage(item), () => postMessage(item, '*'), () => b.postMessage(item),
                    () => performance.mark('a', {detail:item})]) {
                    try { call(); failed.push('allowed'); }
                    catch(e) { if (e.name !== 'DataCloneError') failed.push(e.name); }
                }
            }
            w.terminate();
            c.port1.close();
            c.port2.close();
            b.close();
            const transfer = new ArrayBuffer(16);
            try { structuredClone([transfer, m], {transfer: [transfer]}); }
            catch(e) { if (e.name !== 'DataCloneError') failed.push(e.name); }
            return [transfer.byteLength, failed.join()].join();
        })()"#).unwrap(), "16,", "{url}");
    }
}

#[test]
fn an_https_frame_also_needs_secure_ancestors() {
    struct Frames;
    impl ResourceProvider for Frames {
        fn provide(&self, url: &AppUrl) -> Result<Option<Resource>, NavigationError> {
            let html = match url.path() {
                "/" => {
                    r#"<body><script>onmessage = e => window.report = e.data</script><iframe src="https://child.test/page"></iframe>"#
                }
                "/page" => {
                    r#"<script>parent.postMessage([isSecureContext, typeof crypto.subtle, typeof navigator.storage].join(), '*')</script>"#
                }
                _ => return Ok(None),
            };
            Ok(Some(Resource::new("text/html", html.as_bytes())))
        }
    }
    let mut browser =
        Browser::with_resource_provider(Default::default(), Rc::new(Frames)).with_web_mode(true);
    for (url, expected) in [
        ("http://example.test/", "false,undefined,undefined"),
        ("https://example.test/", "true,object,object"),
    ] {
        browser.navigate(url).unwrap();
        for _ in 0..10 {
            browser.advance_time(16).unwrap();
        }
        assert_eq!(
            browser.evaluate_script("window.report").unwrap(),
            expected,
            "{url} {:?}",
            browser.console_logs()
        );
    }
}

#[test]
fn a_content_script_uses_the_documents_time_zone_and_language() {
    struct Zone;
    impl ceri_engine::TimeZone for Zone {
        fn offset_minutes(&self, t: f64) -> i32 {
            if t < 1_777_000_000_000.0 { 120 } else { 180 }
        }
    }
    const CLOCK: &str = "[new Date(1768998852000).getTimezoneOffset(),new Date(1784637252000).getTimezoneOffset(),navigator.language].join(',')";
    for local in [true, false] {
        let scripts = Arc::new(Scripts {
            revision: AtomicU64::new(1),
            entries: |_| {
                vec![script(
                    PACKAGE,
                    ScriptTiming::End,
                    &format!("document.body.dataset.clock = {CLOCK}"),
                )]
            },
        });
        let mut browser =
            Browser::with_resource_provider(Default::default(), Rc::new(Site("<body>")))
                .with_web_mode(true)
                .with_locale("en-GB".to_string())
                .with_content_scripts(scripts);
        if local {
            browser = browser.with_time_zone(Rc::new(Zone));
        }
        browser.navigate("https://example.test/").unwrap();
        browser.advance_time(16).unwrap();
        let wanted = if local {
            "-120,-180,en-GB"
        } else {
            "0,0,en-GB"
        };
        assert_eq!(browser.evaluate_script(CLOCK).unwrap(), wanted);
        assert_eq!(
            browser
                .evaluate_script("document.body.dataset.clock")
                .unwrap(),
            wanted
        );
    }
}

#[test]
fn the_document_worker_and_isolated_world_use_the_final_requests_user_agent() {
    use ceri_engine::{ResourceRequest, ResourceResponse};
    use std::collections::BTreeMap;

    struct Provider;
    impl ResourceProvider for Provider {
        fn provide(&self, _: &AppUrl) -> Result<Option<Resource>, NavigationError> {
            unreachable!()
        }

        fn provide_response(
            &self,
            request: &ResourceRequest,
        ) -> Result<Option<ResourceResponse>, NavigationError> {
            let response = match request.url().path() {
                "/start" => ResourceResponse::new(302, "text/plain", BTreeMap::from([("location".into(), "/".into())]), b"")?.with_user_agent("redirect"),
                "/" => ResourceResponse::new(200, "text/html", BTreeMap::from([("user-agent".into(), "server".into())]), br#"
                    <body><script>
                      window.agent = navigator.userAgent;
                      const worker = new Worker(URL.createObjectURL(new Blob(
                          ["postMessage([navigator.userAgent, navigator.appVersion, navigator.platform].join('|'))"],
                          {type: 'text/javascript'}
                      )));
                      worker.onmessage = event => window.report = event.data;
                    </script>
                "#)?.with_user_agent("Mozilla/5.0 (iPhone; Test)"),
                "/next" => ResourceResponse::new(200, "text/html", BTreeMap::new(), b"<body>")?,
                _ => return Ok(None),
            };
            Ok(Some(response))
        }
    }

    let scripts = Arc::new(Scripts {
        revision: AtomicU64::new(1),
        entries: |_| {
            vec![script(
                PACKAGE,
                ScriptTiming::End,
                "document.body.dataset.seen = navigator.userAgent",
            )]
        },
    });
    let mut browser = Browser::with_resource_provider(Default::default(), Rc::new(Provider))
        .with_web_mode(true)
        .with_content_scripts(scripts);
    browser.navigate("https://example.test/start").unwrap();
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
    while browser.evaluate_script("typeof report").unwrap() != "string" {
        assert!(
            std::time::Instant::now() < deadline,
            "{:?}",
            browser.console_logs()
        );
        browser.pump().unwrap();
        browser.advance_time(16).unwrap();
        std::thread::sleep(std::time::Duration::from_millis(1));
    }
    assert_eq!(
        browser
            .evaluate_script(
                "agent === document.body.dataset.seen && agent === navigator.userAgent"
            )
            .unwrap(),
        "true"
    );
    assert_eq!(
        browser.evaluate_script("report").unwrap(),
        "Mozilla/5.0 (iPhone; Test)|5.0 (iPhone; Test)|iPhone"
    );
    browser.navigate("https://example.test/next").unwrap();
    assert!(
        browser
            .evaluate_script("navigator.userAgent")
            .unwrap()
            .contains("Ceri/")
    );
}

#[test]
fn isolated_scripts_can_message_a_frame_without_borrowing_page_wrappers() {
    let (mut browser, _) = open("<body><p>Article</p>", |_| {
        vec![script(
            PACKAGE,
            ScriptTiming::End,
            r#"
            const box = document.createElement('iframe');
            const data = document.body.dataset;
            window.addEventListener('message', e => {
                if (e.source === box.contentWindow && e.data.reply) {
                    data.reply = [e.origin, e.data.reply, box.contentDocument === null].join('|');
                    e.data.reply = 'changed';
                }
            });
            box.onload = () => box.contentWindow.postMessage({text:'hello'}, location.origin);
            box.srcdoc = "<script>addEventListener('message', e => { if (e.source === parent) parent.postMessage({reply:e.data.text}, '*') })</script>";
            document.body.append(box);
        "#,
        )]
    });
    for _ in 0..6 {
        browser.pump().unwrap();
        browser.advance_time(16).unwrap();
    }
    assert_eq!(
        browser
            .evaluate_script("[frames.length, document.body.dataset.reply].join('|')")
            .unwrap(),
        "1|https://example.test|hello|true"
    );
}

#[test]
fn extension_frame_loads_its_private_assets_and_exchanges_messages_across_origins() {
    let (mut browser, _) = open("<body><p>Article</p>", |_| {
        vec![script(
            PACKAGE,
            ScriptTiming::End,
            r#"
            const box = document.createElement('iframe');
            window.addEventListener('message', e => {
                if (e.source === box.contentWindow && e.origin === chrome.runtime.getURL('').slice(0, -1)) {
                    document.body.dataset.reply = e.data.report;
                    e.data.report = 'changed';
                }
            });
            box.onload = () => {
                box.contentWindow.postMessage({text:'other'}, 'chrome-extension://bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb/');
                box.contentWindow.postMessage({text:'hello'}, chrome.runtime.getURL('*'));
            };
            box.src = chrome.runtime.getURL('box/page.html?tab=7');
            setTimeout(() => document.body.append(box), 5);
        "#,
        )]
    });
    for _ in 0..15 {
        browser.pump().unwrap();
        browser.advance_time(16).unwrap();
    }
    assert_eq!(
        browser.evaluate_script("[frames.length, document.querySelector('iframe').contentDocument === null, document.body.dataset.reply].join('|')").unwrap(),
        format!("1|true|hello,{PACKAGE},?tab=7,undefined,undefined,19px")
    );
    assert_eq!(
        browser.evaluate_script("typeof chrome").unwrap(),
        "undefined"
    );
}

#[test]
fn extension_frame_respects_the_parent_policy_and_never_opens_private_pages() {
    for (html, path, sandbox, retired) in [
        ("<body>", "box/hidden.html", false, false),
        ("<body>", "box/page.html?locked", false, false),
        ("<body>", "box/readme.txt", false, false),
        ("<body>", "box/page.html?tab=7", true, false),
        ("<body>", "box/page.html?tab=7", false, true),
        (
            "<meta http-equiv='Content-Security-Policy' content=\"frame-src 'none'\"><body>",
            "box/page.html?tab=7",
            false,
            false,
        ),
    ] {
        let (mut browser, scripts) = open(html, |_| Vec::new());
        if retired {
            scripts.revision.store(2, Ordering::Relaxed);
        }
        let url = format!("chrome-extension://{PACKAGE}/{path}");
        browser
            .evaluate_script(&format!(
                r#"
            window.replies = 0;
            addEventListener('message', () => replies++);
            const box = document.createElement('iframe');
            box.onload = () => box.contentWindow.postMessage({{text:'hello'}}, '*');
            if ({sandbox}) box.setAttribute('sandbox','allow-scripts');
            box.src = '{url}';
            document.body.appendChild(box);
        "#
            ))
            .unwrap();
        for _ in 0..10 {
            browser.pump().unwrap();
            browser.advance_time(16).unwrap();
        }
        assert_eq!(
            browser.evaluate_script("replies").unwrap(),
            "0",
            "{html} {path} {sandbox} {retired}"
        );
    }
}

#[test]
fn extension_url_parsing_keeps_queries_and_rejects_other_authorities() {
    let url = format!("chrome-extension://{PACKAGE}/dir/frame.html?tab=4#link");
    let parsed = AppUrl::parse_extension(&url).unwrap();
    assert_eq!(parsed.to_string(), url);
    assert_eq!(parsed.origin(), format!("chrome-extension://{PACKAGE}"));
    assert_eq!(parsed.resolve("../panel.js").unwrap().path(), "/panel.js");
    assert!(AppUrl::parse_web(&url).is_err());
    for input in [
        format!("chrome-extension://{PACKAGE}:44/a.html"),
        format!("chrome-extension://user@{PACKAGE}/a.html"),
        format!("chrome-extension://{PACKAGE}/a\\\\b.html"),
        format!("chrome-extension://{PACKAGE}q/a.html"),
        format!("https://{PACKAGE}/a.html"),
        "chrome-extension://abc/a.html".to_owned(),
    ] {
        assert!(AppUrl::parse_extension(&input).is_none(), "{input}");
    }
}

fn injection(source: &str) -> ScriptInjection {
    ScriptInjection {
        url: "https://example.test/".into(),
        extension_id: PACKAGE.into(),
        revision: 1,
        document_id: None,
        main_world: false,
        immediately: false,
        js: vec![source.into()],
    }
}

fn inject(browser: &mut Browser, request: ScriptInjection) -> Result<serde_json::Value, String> {
    let (send, receive) = std::sync::mpsc::channel();
    browser.inject_script(request, move |reply| send.send(reply).unwrap());
    serde_json::from_str(&receive.try_recv().expect("script reply")?).map_err(|e| e.to_string())
}

#[test]
fn programmatic_injection_reuses_the_extension_world_and_waits_for_promises() {
    let (mut browser, _) = open("<body>visible</body>", |_| {
        vec![script(PACKAGE, ScriptTiming::Start, "window.count = 2")]
    });
    let mut request = injection("count += 1");
    request
        .js
        .push("({n: count, id: chrome.runtime.id})".into());
    let first = inject(&mut browser, request).unwrap();
    let id = first[0]["documentId"].as_str().unwrap();
    assert_eq!(id.len(), 32);
    assert!(
        id.bytes()
            .all(|b| b.is_ascii_hexdigit() && !b.is_ascii_lowercase())
    );
    assert_ne!(id, "00000000000000000000000000000000");
    assert_eq!(
        first,
        serde_json::json!([{"frameId":0,"documentId":id,"result":{"n":3,"id":PACKAGE}}])
    );
    let mut delayed = injection("new Promise(r => setTimeout(() => r(++count), 40))");
    delayed.document_id = Some(id.to_ascii_lowercase());
    let (send, receive) = std::sync::mpsc::channel();
    browser.inject_script(delayed, move |reply| send.send(reply).unwrap());
    assert!(receive.try_recv().is_err());
    browser.advance_time(70).unwrap();
    let last: serde_json::Value =
        serde_json::from_str(&receive.try_recv().unwrap().unwrap()).unwrap();
    assert_eq!(last[0]["result"], 4);
    assert_eq!(last[0]["documentId"], id);
    let mut page = injection(
        "document.body.dataset.id='page'; [typeof count, typeof globalThis.chrome?.runtime]",
    );
    page.main_world = true;
    let result = inject(&mut browser, page).unwrap();
    assert_eq!(
        result[0]["result"],
        serde_json::json!(["undefined", "undefined"])
    );
    assert_eq!(result[0]["documentId"], id);
    let value = inject(&mut browser, injection("[count, document.body.dataset.id]")).unwrap();
    assert_eq!(value[0]["result"], serde_json::json!([4, "page"]));
}

#[test]
fn new_injection_worlds_check_document_identity_and_extension_access_before_running() {
    let (mut browser, provider) = open("<body></body>", |_| vec![]);
    let value = inject(
        &mut browser,
        injection("window.t = 9; chrome.runtime.getManifest().name"),
    )
    .unwrap();
    assert_eq!(value[0]["result"], "Test");
    for source in [
        "void 0",
        "Promise.reject('test')",
        "throw 'test'",
        "(() => {let x={};x.x=x;return x})()",
    ] {
        let reply = inject(&mut browser, injection(source)).unwrap();
        assert_eq!(reply[0]["result"], serde_json::Value::Null);
    }
    assert_eq!(
        inject(&mut browser, injection("t")).unwrap()[0]["result"],
        9
    );
    let change = || injection("document.title = 'changed'");
    let mut old = change();
    old.document_id = Some(value[0]["documentId"].as_str().unwrap().into());
    browser.reload().unwrap();
    browser.advance_time(16).unwrap();
    assert!(inject(&mut browser, old).is_err());
    let mut moved = change();
    moved.url = "https://other.example/".into();
    assert!(inject(&mut browser, moved).is_err());
    let mut unavailable = change();
    unavailable.extension_id = "bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb".into();
    unavailable.main_world = true;
    assert!(inject(&mut browser, unavailable).is_err());
    provider.revision.store(2, Ordering::SeqCst);
    assert!(inject(&mut browser, change()).is_err());
    assert_ne!(
        browser.evaluate_script("document.title").unwrap(),
        "changed"
    );
}

#[test]
fn content_scripts_follow_parsing_and_receive_the_page_load_events_once() {
    let (mut browser, _) = open(
        "<html><head><script>document.documentElement.dataset.steps += 'page ';</script></head>
         <body><main>parsed</main></body></html>",
        |_| {
            vec![
                script(
                    "first",
                    ScriptTiming::Start,
                    "const root = document.documentElement;
                     root.dataset.steps = document.readyState + ':' + (document.body === null) + ' ';
                     document.addEventListener('readystatechange', () => {
                         root.dataset.steps += document.readyState + ' ';
                     });
                     window.addEventListener('load', event => {
                         root.dataset.steps += 'load:' + (event.target === document);
                     });",
                ),
                script(
                    "first",
                    ScriptTiming::End,
                    "root.dataset.end = document.querySelector('main').textContent;
                     document.addEventListener('DOMContentLoaded', () => {
                         root.dataset.steps += 'dom:' + document.readyState + ' ';
                     });",
                ),
                script(
                    "first",
                    ScriptTiming::Idle,
                    "root.dataset.idle = root.dataset.end + ':' + root.dataset.steps.includes('dom:');",
                ),
            ]
        },
    );
    assert_eq!(
        browser
            .evaluate_script("document.documentElement.dataset.steps")
            .unwrap(),
        "loading:true page interactive dom:interactive complete load:true"
    );
    assert_eq!(
        browser
            .evaluate_script("document.documentElement.dataset.idle")
            .unwrap(),
        "parsed:true"
    );
}

#[test]
fn isolated_worlds_share_markup_but_keep_their_own_globals_wrappers_and_prototypes() {
    let (mut browser, _) = open(
        "<body><script>
            window.token = 'page';
            document.body.token = 'page';
            Element.prototype.mark = 'page';
         </script></body>",
        |_| {
            vec![
                script(
                    "first",
                    ScriptTiming::End,
                    "const body = document.body;
                     body.dataset.before = [typeof window.token, typeof body.token, typeof body.mark].join();
                     window.token = body.token = Element.prototype.mark = 'first';",
                ),
                script(
                    "second",
                    ScriptTiming::End,
                    "const body = document.body;
                     body.dataset.second = [typeof window.token, typeof body.token, typeof body.mark,
                                            document.defaultView === window].join();
                     window.token = body.token = Element.prototype.mark = 'second';",
                ),
                script(
                    "first",
                    ScriptTiming::Idle,
                    "body.dataset.after = [window.token, body.token, body.mark].join();",
                ),
                ContentScript {
                    main_world: true,
                    ..script(
                        "first",
                        ScriptTiming::End,
                        "window.seen = [token, document.body.token, document.body.mark].join();",
                    )
                },
            ]
        },
    );
    assert_eq!(
        browser
            .evaluate_script(
                "const data = document.body.dataset;
             [data.before, data.second, data.after, window.seen].join('|')"
            )
            .unwrap(),
        "undefined,undefined,undefined|undefined,undefined,undefined,true|first,first,first|page,page,page"
    );
}

#[test]
fn an_extension_route_changes_the_page_address_and_back_restores_each_world() {
    let (mut browser, _) = open(
        r#"<button id="go">Go</button><script>
            const data = document.body.dataset;
            history.replaceState({kind:'home'}, '', '/home');
            document.addEventListener('click', () => {
                data.page = [location.pathname, history.state?.kind, history.length, navigation.currentEntry.index].join();
                history.replaceState({kind:'changed'}, '', '/news/weekly');
            });
            addEventListener('popstate', e => {
                data.pop = [location.pathname, e.state?.kind, history.state === e.state].join();
            });
        </script>"#,
        |_| {
            vec![script(
                "reader",
                ScriptTiming::Start,
                r#"document.addEventListener('click', () => {
                const data = document.body.dataset;
                data.before = [location.pathname, history.state?.kind, history.length].join();
                history.pushState({kind:'news'}, '', '/news');
                history.state.kind = 'local';
                data.now = [location.pathname, history.state.kind, navigation.currentEntry.index].join();
                setTimeout(() => {
                    data.later = [location.pathname, history.state?.kind, history.length, navigation.currentEntry.index].join();
                }, 10);
            }, true);
            addEventListener('popstate', e => {
                const data = document.body.dataset;
                data.world = [location.pathname, e.state?.kind, history.state === e.state].join();
                if (e.state) e.state.kind = 'extension';
            });"#,
            )]
        },
    );
    browser.click_id("go").unwrap();
    browser.advance_time(30).unwrap();
    assert_eq!(
        browser
            .evaluate_script("[data.before, data.now, data.page, data.later].join('|')")
            .unwrap(),
        "/home,home,1|/news,local,1|/news,news,2,1|/news/weekly,changed,2,1"
    );
    assert_eq!(browser.current_url().unwrap().path(), "/news/weekly");
    assert_eq!(browser.history().len(), 2);
    assert!(browser.back().unwrap());
    assert_eq!(browser.current_url().unwrap().path(), "/home");
    assert_eq!(
        browser
            .evaluate_script("[data.pop, data.world, history.state.kind].join('|')")
            .unwrap(),
        "/home,home,true|/home,home,true|home"
    );
    assert!(browser.forward().unwrap());
    assert_eq!(
        browser
            .evaluate_script("[data.pop, data.world].join('|')")
            .unwrap(),
        "/news/weekly,changed,true|/news/weekly,changed,true"
    );
}

#[test]
fn separate_extensions_see_each_others_entries_and_can_traverse_them() {
    let (mut browser, _) = open("<body><p>home</p></body>", |_| {
        vec![
            script(
                "first",
                ScriptTiming::End,
                "history.pushState('first', '', '/one');
                 navigation.updateCurrentEntry({state: {name: 'note'}});
                 addEventListener('popstate', () => {
                     document.body.dataset.back = [location.pathname, history.state,
                         navigation.currentEntry.getState()?.name].join();
                 });",
            ),
            script(
                "second",
                ScriptTiming::End,
                "document.body.dataset.note = [location.pathname, history.state,
                     navigation.currentEntry.getState()?.name].join();
                 history.pushState('second', '', '/two');
                 setTimeout(() => history.back(), 50);",
            ),
        ]
    });
    assert_eq!(
        browser
            .evaluate_script("[document.body.dataset.note, location.pathname, history.state, history.length].join('|')")
            .unwrap(),
        "/one,first,note|/two|second|3"
    );
    browser.advance_time(80).unwrap();
    assert_eq!(browser.current_url().unwrap().path(), "/one");
    assert_eq!(
        browser
            .evaluate_script(
                "[document.body.dataset.back, navigation.currentEntry.getState()?.name].join('|')"
            )
            .unwrap(),
        "/one,first,note|note"
    );
}

#[test]
fn an_isolated_timer_can_navigate_the_tab_and_cannot_rewrite_another_origin() {
    let (mut browser, _) = open("<p>news</p>", |_| {
        vec![script(
            "reader",
            ScriptTiming::End,
            r#"try { history.pushState(null, '', 'https://other.test/'); }
               catch (e) { document.title = e.name; }
               setTimeout(() => location.assign('/next'), 45);"#,
        )]
    });
    assert_eq!(
        browser.evaluate_script("document.title").unwrap(),
        "SecurityError"
    );
    browser.advance_time(80).unwrap();
    assert_eq!(browser.current_url().unwrap().path(), "/next");
    assert_eq!(browser.history().len(), 2);
    assert!(browser.back().unwrap());
    assert_eq!(browser.current_url().unwrap().path(), "/");
}

#[test]
fn custom_events_on_a_detached_node_deliver_independent_data_to_the_listener() {
    let (mut browser, _) = open("<p>page</p>", |_| {
        vec![
            ContentScript {
                main_world: true,
                ..script(
                    "first",
                    ScriptTiming::Start,
                    "const port = document.createElement('span');
                     port.id = 'events'; document.documentElement.append(port);
                     Object.prototype.world = 'page';",
                )
            },
            script(
                "first",
                ScriptTiming::Start,
                "const port = document.getElementById('events');
                 port.remove();
                 Object.prototype.world = 'first';
                 port.addEventListener('request', e => {
                     const data = e.detail;
                     port.dataset.first = [e.target === port, e.isTrusted, data.world,
                         data.args.join('/'), data.self === data, data.link === data.args].join();
                     data.args[0] = 'updated';
                     e.preventDefault();
                 });
                 port.addEventListener('request', e => port.dataset.next = e.detail.args[0]);",
            ),
        ]
    });
    let result = browser.evaluate_script(
        "const data = {args:['open', 3]}; data.self = data; data.link = data.args;
         const accepted = port.dispatchEvent(new CustomEvent('request', {detail:data, cancelable:true}));
         [accepted, port.dataset.first, port.dataset.next, data.world, data.args[0]].join('|')",
    ).unwrap();
    assert_eq!(
        result,
        "false|true,false,first,open/3,true,true|updated|page|open"
    );
}

#[test]
fn event_details_do_not_pass_page_objects_or_references_between_extensions() {
    let (mut browser, _) = open("<p>page</p>", |_| {
        vec![
            script(
                "one",
                ScriptTiming::Start,
                "window.addEventListener('data', e => {
                     if (e.detail) e.detail.text = 'changed';
                 });",
            ),
            script(
                "two",
                ScriptTiming::Start,
                "window.addEventListener('data', e => {
                     const data = e.detail;
                     document.body.dataset.seen = data === null ? 'null' :
                        [data.text, Object.hasOwn(data, '__proto__'), data.inherited].join();
                 });",
            ),
        ]
    });
    let result = browser
        .evaluate_script(
            r#"function send(detail) {
              document.body.dataset.seen = 'missing';
              dispatchEvent(new CustomEvent('data', {detail}));
              return document.body.dataset.seen;
           }
           const data = JSON.parse('{"text":"sent","__proto__":{"inherited":"no"}}');
           const shared = new WebAssembly.Memory({initial:1, maximum:1, shared:true});
           [send(data), data.text, send(document.body), send({callback(){}}),
            send({node: document}), send({buffer: shared.buffer}),
            send(new Proxy({}, {})), send({text:'again'})].join('|')"#,
        )
        .unwrap();
    assert_eq!(
        result,
        "sent,true,|sent|null|null|null|null|null|again,false,"
    );
}

#[test]
fn click_listeners_share_cancellation_and_get_local_event_and_node_wrappers() {
    let (mut browser, _) = open(
        r#"<input type=checkbox id=box onclick="document.body.dataset.calls += 'i'">
        <script>
            document.body.dataset.calls = '';
            document.addEventListener('click', event => { event.privateValue = 'page'; }, true);
            document.addEventListener('click', event => {
                document.body.dataset.page = [event.defaultPrevented, event.privateValue].join();
            });
        </script>"#,
        |_| {
            vec![script(
                "first",
                ScriptTiming::End,
                "const box = document.getElementById('box');
             const data = document.body.dataset;
             document.addEventListener('click', event => {
                 data.calls += 'c';
                 data.hidden = typeof event.privateValue;
                 event.privateValue = 'extension';
             }, true);
             box.addEventListener('click', function(event) {
                 data.calls += 't';
                 data.target = [this === box, event.target === box, event.currentTarget === box,
                                event.composedPath()[0] === box, event.privateValue].join();
                 event.preventDefault();
             });
             document.addEventListener('click', () => { data.calls += 'b'; });",
            )]
        },
    );
    browser.click_id("box").expect("click should dispatch");
    assert_eq!(
        browser.evaluate_script(
            "const data = document.body.dataset;
             [data.calls, data.hidden, data.target, data.page, document.getElementById('box').checked].join('|')"
        ).unwrap(),
        "citb|undefined|true,true,true,true,extension|true,page|false"
    );
}

#[test]
fn page_and_extension_observers_both_receive_mutations_and_timers_keep_running() {
    let (mut browser, _) = open(
        "<body><script>
             const observed = [];
             new MutationObserver(records => {
                 for (const record of records) observed.push(record.attributeName);
             }).observe(document.body, { attributes: true, attributeFilter: ['data-page', 'data-timer'] });
         </script></body>",
        |_| vec![script(
            "first",
            ScriptTiming::End,
            "const body = document.body;
             new MutationObserver(records => {
                 body.dataset.observed = [records.length, records[0].target === body].join();
             }).observe(body, { attributes: true, attributeFilter: ['data-page'] });
             setTimeout(() => { body.dataset.timer = 'ran'; }, 40);",
        )],
    );
    browser
        .evaluate_script("document.body.dataset.page = 'updated'")
        .unwrap();
    browser.advance_time(64).unwrap();
    assert_eq!(
        browser.evaluate_script(
            "[document.body.dataset.observed, document.body.dataset.timer, observed.join()].join('|')"
        ).unwrap(),
        "1,true|ran|data-page,data-timer"
    );
}

#[test]
fn injected_css_survives_replacing_a_page_stylesheet() {
    let (mut browser, _) = open(
        "<style id=theme>#target { height: 7px }</style><div id=target></div>",
        |_| {
            vec![ContentScript {
                js: Vec::new(),
                css: vec!["#target { width: 41px }".into()],
                ..script("first", ScriptTiming::End, "")
            }]
        },
    );
    assert_eq!(
        browser
            .evaluate_script(
                "const target = document.getElementById('target');
             const size = () => [target.offsetWidth, target.offsetHeight].join();
             const before = size();
             document.getElementById('theme').textContent = '#target { height: 29px }';
             before + '|' + size()"
            )
            .unwrap(),
        "41,7|41,29"
    );
}

#[test]
fn going_back_reuses_a_page_only_while_the_extension_revision_matches() {
    let (mut browser, scripts) = open("<p>home</p>", |revision| {
        vec![script(
            "first",
            ScriptTiming::End,
            &format!("document.body.dataset.revision = '{revision}'"),
        )]
    });
    let original = browser.document().unwrap();
    for revision in [1, 2] {
        browser.navigate("https://example.test/next").unwrap();
        scripts.revision.store(revision, Ordering::Relaxed);
        assert!(browser.back().unwrap());
        assert_eq!(
            Rc::ptr_eq(&original, &browser.document().unwrap()),
            revision == 1
        );
        assert_eq!(
            browser
                .evaluate_script("document.body.dataset.revision")
                .unwrap(),
            revision.to_string()
        );
    }
}

#[test]
fn listeners_follow_registration_order_across_worlds() {
    let (mut browser, _) = open(
        "<input type=checkbox id=box>
         <script>
             document.addEventListener('click', () => document.body.dataset.log += 'p', true);
             document.addEventListener('click', () => document.body.dataset.log += 'P');
         </script>",
        |_| {
            vec![
                script(
                    "first",
                    ScriptTiming::Start,
                    "document.addEventListener('click', event => {
                         document.body.dataset.log = 'stop';
                         event.preventDefault();
                         event.stopImmediatePropagation();
                     }, {capture: true, once: true});
                     document.addEventListener('click', () => document.body.dataset.log += 'a', true);
                     document.addEventListener('click', () => document.body.dataset.log += 'A');",
                ),
                script(
                    "second",
                    ScriptTiming::End,
                    "document.addEventListener('click', () => document.body.dataset.log += 'b', true);
                     document.addEventListener('click', () => document.body.dataset.log += 'B');",
                ),
                script(
                    "first",
                    ScriptTiming::Idle,
                    "document.addEventListener('click', () => document.body.dataset.log += 'c', true);
                     document.addEventListener('click', () => document.body.dataset.log += 'C');",
                ),
            ]
        },
    );
    let read = "[document.body.dataset.log, document.getElementById('box').checked].join()";
    browser.click_id("box").unwrap();
    assert_eq!(browser.evaluate_script(read).unwrap(), "stop,false");
    browser.click_id("box").unwrap();
    assert_eq!(browser.evaluate_script(read).unwrap(), "stopapbcAPBC,true");
}

#[test]
fn inserted_script_runs_in_the_page_even_if_removed_immediately() {
    let (mut browser, _) = open("<body><p>Article</p></body>", |_| {
        vec![script(
            "first",
            ScriptTiming::Idle,
            "const s = document.createElement('script');
             s.textContent = 'window.received = typeof window.secret';
             window.secret = 'isolated';
             document.body.appendChild(s);
             s.remove();
             try { eval('window.ran = true'); } catch (e) { document.body.dataset.eval = e.name; }
             try { new Function('return 1'); } catch (e) { document.body.dataset.fn = e.name; }",
        )]
    });
    assert_eq!(
        browser
            .evaluate_script(
                "[window.received, document.body.dataset.eval, document.body.dataset.fn].join()"
            )
            .unwrap(),
        "undefined,EvalError,EvalError"
    );
}

#[test]
fn a_runaway_content_observer_does_not_block_the_page_or_another_world() {
    let (mut browser, _) = open("<body></body>", |_| {
        vec![
            script(
                "loop",
                ScriptTiming::Idle,
                "const body = document.body;
                 new MutationObserver(() => body.setAttribute('title', 'loop'))
                     .observe(body, {attributes:true});
                 body.setAttribute('title', 'start');",
            ),
            script(
                "other",
                ScriptTiming::Idle,
                "setTimeout(() => document.title = 'finished', 0)",
            ),
        ]
    });
    assert_eq!(
        browser.evaluate_script("document.title").unwrap(),
        "finished"
    );
}

#[test]
fn isolated_scripts_receive_only_their_own_messages() {
    let (mut browser, _) = open("<body></body>", |_| {
        vec![
            script(
                "first",
                ScriptTiming::Idle,
                "document.body.dataset.first = chrome.i18n.getMessage('NaMe');",
            ),
            script(
                "second",
                ScriptTiming::Idle,
                "document.body.dataset.second = browser.i18n.getMessage('name');",
            ),
        ]
    });
    assert_eq!(
        browser.evaluate_script("[document.body.dataset.first, document.body.dataset.second, typeof chrome, typeof browser].join('|')").unwrap(),
        "first 1|second 1|undefined|undefined"
    );
}

#[test]
fn runtime_metadata_only_reaches_its_isolated_world() {
    let (mut browser, _) = open("<body></body>", |_| {
        vec![
            script(
                "first",
                ScriptTiming::Start,
                "window.descriptor = chrome.runtime.getManifest(); descriptor.name = 'changed';",
            ),
            script(
                "first",
                ScriptTiming::Idle,
                "const api = chrome.runtime;
                 document.body.dataset.first = [api.id, api.getManifest().name, descriptor.name,
                   api.getURL('/ui/icon.svg'), api.getVersion(), api.PlatformOs.WIN,
                   typeof api.getPlatformInfo].join();",
            ),
            script(
                "second",
                ScriptTiming::Idle,
                "document.body.dataset.second = chrome.runtime.id",
            ),
        ]
    });
    assert_eq!(
        browser.evaluate_script("[document.body.dataset.first, document.body.dataset.second, typeof window.chrome, typeof window.descriptor].join('|')").unwrap(),
        "first,first,changed,chrome-extension://first/ui/icon.svg,1.0,win,undefined|second|undefined|undefined"
    );
}

#[test]
fn extension_resources_support_requests_from_content_scripts_and_the_page() {
    let (mut browser, _) = open("<body></body>", |_| {
        vec![script(
            PACKAGE,
            ScriptTiming::Idle,
            "const data = document.body.dataset;
             data.url = chrome.runtime.getURL('/ui/../cards/first theme.json?tag=blue sky#section');
             const request = new Request(data.url).clone();
             data.cloned = request.url === data.url;
             fetch(request, {mode: 'same-origin'}).then(response => {
                 data.response = [response.url, response.status, response.headers.get('content-type')].join();
                 return response.json();
             }).then(item => data.theme = item.theme);",
        )]
    });
    let url = format!("chrome-extension://{PACKAGE}/cards/first%20theme.json?tag=blue%20sky");
    assert_eq!(
        browser
            .evaluate_script(
                "const data = document.body.dataset;
                 [data.url, data.cloned, data.response, data.theme].join('|')"
            )
            .unwrap(),
        format!("{url}#section|true|{url},200,application/json|blue")
    );
    browser
        .evaluate_script(
            "const url = data.url;
         fetch(url).then(r => r.arrayBuffer()).then(b => data.bytes = new TextDecoder().decode(b));
         fetch(url, {method: 'HEAD'}).then(async r => {
             const copy = r.clone();
             const text = await r.text();
             data.head = [r.status, (await copy.json()).theme, text.length, r.bodyUsed].join();
         });
         fetch(url, {mode: 'no-cors'}).then(r => data.opaque = r.type + ':' + r.status);
         fetch(url, {mode: 'same-origin'}).catch(() => data.origin = 'blocked');
         const post = new Request(url, {method: 'POST', body: 'ignored'});
         fetch(post).then(r => r.json()).then(v => data.post = v.theme + ':' + post.bodyUsed);
         fetch(url, {credentials: 'include'}).then(r => data.credentials = r.type);
         fetch(url, {integrity: 'sha256-47DEQpj8HBSa+/TImW+5JCeuQeRkm5NMpJWZG3hSuFU='})
             .catch(() => data.integrity = 'blocked');
         fetch(url, {signal: AbortSignal.abort('stop')}).catch(reason => data.abort = reason);
         fetch(url.replace('first', 'private')).catch(() => data.denied = 'blocked');",
        )
        .unwrap();
    browser.pump().unwrap();
    assert_eq!(
        browser
            .evaluate_script(
                "[data.bytes, data.head, data.opaque, data.origin, data.post, data.integrity,
              data.abort, data.denied, data.credentials].join('|')"
            )
            .unwrap(),
        r#"{"theme":"blue"}|200,blue,16,true|basic:200|blocked|blue:true|blocked|stop|blocked|basic"#
    );
}

#[test]
fn extension_file_ranges_select_one_slice_and_keep_status_200() {
    let (mut browser, _) = open("<body></body>", |_| Vec::new());
    browser.evaluate_script(
        "const url = 'chrome-extension://aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa/cards/first%20theme.json?tag=blue%20sky';
         const ranges = ['2-6','10-','-6','13-900','20-','x','9-5','0-1,4-5'];
         const results = [];
         ranges.forEach((value,i) => {
             fetch(url, {headers: {Range: 'bytes=' + value}})
               .then(async r => results[i] = r.status + ':' + await r.text())
               .catch(e => results[i] = e.name);
         });"
    ).unwrap();
    browser.pump().unwrap();
    assert_eq!(
        browser.evaluate_script("results.join('|')").unwrap(),
        r#"200:theme|200:blue"}|200:blue"}|200:e"}|TypeError|TypeError|TypeError|TypeError"#
    );
}

#[test]
fn the_page_connect_policy_still_applies_to_network_requests() {
    let (mut browser, _) = open(
        r#"<meta http-equiv="Content-Security-Policy" content="connect-src 'none'"><body></body>"#,
        |_| {
            vec![script(
                PACKAGE,
                ScriptTiming::Idle,
                "const data = document.body.dataset;
                 data.url = chrome.runtime.getURL('cards/first theme.json?tag=blue sky');
                 fetch(data.url).then(r => r.json()).then(item => data.theme = item.theme);",
            )]
        },
    );
    browser
        .evaluate_script(
            "const data = document.body.dataset;
             fetch(data.url).then(r => r.json()).then(item => data.page = item.theme);
             fetch('/ordinary.txt').catch(() => data.network = 'blocked');",
        )
        .unwrap();
    browser.pump().unwrap();
    assert_eq!(
        browser
            .evaluate_script("[data.theme, data.page, data.network].join()")
            .unwrap(),
        "blue,blue,blocked"
    );
}

#[test]
fn extension_images_paint_in_inserted_elements_and_injected_styles() {
    let (mut browser, _) = open(
        "<style>body{margin:0}img,div{display:block;width:12px;height:12px}</style><div></div>
         <script>
            document.addEventListener('load', event => {
                const img = event.target;
                if (img.tagName === 'IMG') document.body.dataset.page = img.naturalWidth + ':' + img.currentSrc;
            }, true);
         </script>",
        |_| {
            vec![ContentScript {
                css: vec![format!(
                    "div {{ background-image:url(chrome-extension://{PACKAGE}/tile.png) }}"
                )],
                ..script(
                    PACKAGE,
                    ScriptTiming::Idle,
                    "const icon = document.createElement('img');
                     icon.onload = () => icon.dataset.loaded = icon.naturalWidth;
                     icon.src = chrome.runtime.getURL('icon.png');
                     document.body.appendChild(icon);
                     icon.decode().then(() => icon.dataset.decoded = icon.currentSrc);",
                )
            }]
        },
    );
    let viewport = Size {
        width: 48.0,
        height: 48.0,
    };
    browser.set_viewport(viewport, 1.0);
    browser.pump().unwrap();
    browser.advance_time(16).unwrap();
    let url = format!("chrome-extension://{PACKAGE}/icon.png");
    assert_eq!(
        browser
            .evaluate_script(
                "const data = document.querySelector('img').dataset;
             [document.body.dataset.page, data.loaded, data.decoded].join('|')"
            )
            .unwrap(),
        format!("1:{url}|1|{url}")
    );
    let canvas = browser.paint(viewport).unwrap();
    for (y, expected) in [(6, [255, 0, 0, 255]), (18, [0, 0, 255, 255])] {
        let start = ((y * canvas.width() + 6) * 4) as usize;
        assert_eq!(
            &canvas.rgba_pixels()[start..start + 4],
            &expected,
            "row {y}"
        );
    }
}

#[test]
fn approved_package_pixels_are_readable_in_a_canvas() {
    let (mut browser, _) = open("<body></body>", |_| {
        vec![script(
            PACKAGE,
            ScriptTiming::Idle,
            "for (const mode of ['plain', 'anonymous', 'use-credentials']) {
                 const icon = document.createElement('img');
                 if (mode !== 'plain') icon.crossOrigin = mode;
                 icon.src = chrome.runtime.getURL('icon.png');
                 document.body.appendChild(icon);
             }",
        )]
    });
    browser.advance_time(16).unwrap();
    assert_eq!(
        browser
            .evaluate_script(
                "Array.from(document.images, img => {
                const ctx = document.createElement('canvas').getContext('2d');
                ctx.drawImage(img, 0, 0);
                try { return ctx.getImageData(0, 0, 1, 1).data[2] }
                catch (err) { return err.name }
            }).join()"
            )
            .unwrap(),
        "255,255,255"
    );
}

#[test]
fn an_isolated_world_can_replace_a_picture_with_an_approved_package_image() {
    let replace = |_| {
        vec![script(
            PACKAGE,
            ScriptTiming::Idle,
            "const img = document.querySelector('img');
             img.onload = img.onerror = e => img.dataset.event = e.type;
             img.src = chrome.runtime.getURL('icon.png');
             img.decode().then(() => img.dataset.decode = 'ok', e => img.dataset.decode = e.name);",
        )]
    };
    for (html, expected) in [
        (
            r#"<img src="data:image/svg+xml,%3Csvg xmlns='http://www.w3.org/2000/svg' width='7' height='7'/%3E">"#,
            "load,ok,1",
        ),
        (
            r#"<meta http-equiv="Content-Security-Policy" content="img-src 'none'"><img>"#,
            "load,ok,1",
        ),
    ] {
        let (mut browser, _) = open(html, replace);
        browser.advance_time(16).unwrap();
        assert_eq!(
            browser
                .evaluate_script(
                    "const img = document.querySelector('img');
                     [img.dataset.event, img.dataset.decode, img.naturalWidth].join()"
                )
                .unwrap(),
            expected
        );
    }
}

#[test]
fn subframes_cannot_reuse_the_main_documents_package_grant() {
    let (mut browser, _) = open(
        r#"<img src='chrome-extension://aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa/icon.png'>
        <iframe srcdoc="<body><img src='chrome-extension://aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa/icon.png'>
        <script>
            fetch('chrome-extension://aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa/icon.png')
                .then(() => parent.read = 'unexpected', e => parent.read = e.name);
        </script>"></iframe>"#,
        |_| Vec::new(),
    );
    browser.advance_time(16).unwrap();
    assert_eq!(
        browser
            .evaluate_script(
                "[window.read, document.querySelector('img').naturalWidth,
          frames[0].document.querySelector('img').naturalWidth].join()"
            )
            .unwrap(),
        "TypeError,1,0"
    );
}

#[test]
fn revoked_package_images_cannot_load_from_cache_or_after_reload() {
    let (mut browser, scripts) = open(
        "<style>body{margin:0;background:white}img,div{display:block;width:12px;height:12px}</style>
         <img src='chrome-extension://aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa/icon.png'>",
        |_| Vec::new(),
    );
    let width = "document.querySelector('img').naturalWidth";
    assert_eq!(browser.evaluate_script(width).unwrap(), "1");
    scripts.revision.store(2, Ordering::Relaxed);
    browser
        .evaluate_script(
            "const copy = new Image();
             copy.src = document.querySelector('img').currentSrc;
             document.body.appendChild(copy);
             const tile = document.createElement('div');
             tile.style.backgroundImage = 'url(' + copy.src + ')';
             document.body.appendChild(tile);",
        )
        .unwrap();
    browser.advance_time(16).unwrap();
    assert_eq!(browser.evaluate_script(width).unwrap(), "1");
    assert_eq!(
        browser
            .evaluate_script("[copy.complete, copy.naturalWidth].join()")
            .unwrap(),
        "true,0"
    );
    let canvas = browser
        .paint(Size {
            width: 48.,
            height: 48.,
        })
        .unwrap();
    let blue = |y: usize| {
        let start = (y * canvas.width() as usize + 6) * 4;
        canvas.rgba_pixels()[start..start + 3] == [0, 0, 255]
    };
    assert!(blue(6));
    assert!(!blue(18) && !blue(30));
    assert_eq!(browser.reload().unwrap(), NavigationStatus::Loaded);
    browser.advance_time(16).unwrap();
    assert_eq!(browser.evaluate_script(width).unwrap(), "0");
}

#[test]
fn isolated_scripts_receive_messages_only_for_their_live_document() {
    use ceri_engine::{ContentScriptChannel, ContentScriptClient};
    use serde_json::{Value, json};
    use std::sync::Mutex;

    #[derive(Default)]
    struct Mail {
        clients: Mutex<Vec<ContentScriptClient>>,
        replies: Arc<Mutex<Vec<Value>>>,
    }

    struct Answers(Arc<Mutex<Vec<Value>>>);

    impl CommandRouter for Answers {
        fn invoke(&self, call: CommandCall, _: CommandReply) {
            panic!("unexpected command {}", call.command);
        }

        fn event(&self, extension: &str, name: &str, payload: &str) {
            assert_eq!(extension, PACKAGE);
            assert_eq!(name, "response");
            self.0
                .lock()
                .unwrap()
                .push(serde_json::from_str(payload).unwrap());
        }
    }

    impl ContentScriptChannel for Answers {
        fn set_active(&self, active: bool) {
            self.0.lock().unwrap().push(json!({"active": active}));
        }
    }

    impl ContentScripts for Mail {
        fn revision(&self) -> u64 {
            1
        }

        fn for_page(&self, _: &AppUrl) -> (u64, Vec<ContentScript>) {
            (
                1,
                vec![script(
                    PACKAGE,
                    ScriptTiming::Start,
                    r#"
                const listen = browser.runtime.onMessage;
                function receiver(request, sender, reply) {
                    if (request === 'read') {
                        reply([sender.id, typeof chrome.tabs, typeof chrome.storage, typeof window.ceri]);
                        reply('too late');
                    } else if (request === 'delay') {
                        setTimeout(() => reply('later'), 5);
                        return true;
                    } else if (request === 'async') {
                        return Promise.resolve('from promise');
                    } else if (request === 'stop') {
                        listen.removeListener(receiver);
                    }
                }
                listen.addListener(receiver);
            "#,
                )],
            )
        }

        fn has_storage(&self, _: &str) -> bool {
            false
        }

        fn open_channel(
            &self,
            _: &str,
            _: &AppUrl,
            _: u64,
            client: ContentScriptClient,
        ) -> Option<Rc<dyn ContentScriptChannel>> {
            self.clients.lock().unwrap().push(client);
            Some(Rc::new(Answers(self.replies.clone())))
        }
    }

    let mail = Arc::new(Mail::default());
    let mut browser =
        Browser::with_resource_provider(ResourceBundle::default(), Rc::new(Site("<body>")))
            .with_web_mode(true)
            .with_content_scripts(mail.clone());
    browser.navigate("https://example.test/").unwrap();
    browser.advance_time(16).unwrap();
    let first = mail.clients.lock().unwrap().pop().unwrap();
    let send =
        |id, message| (first.message)(json!({"id":id,"message":message,"sender":{"id":PACKAGE}}));
    assert!(send(1, "read") && send(2, "delay") && send(3, "async"));
    browser.pump().unwrap();
    browser.advance_time(40).unwrap();
    let mut got = std::mem::take(&mut *mail.replies.lock().unwrap());
    got.sort_by_key(|event| event["id"].as_u64());
    assert_eq!(
        got,
        [
            json!({"id":1,"value":[PACKAGE,"undefined","undefined","undefined"]}),
            json!({"id":2,"value":"later"}),
            json!({"id":3,"value":"from promise"}),
        ]
    );
    assert!(send(4, "stop") && send(5, "absent"));
    browser.pump().unwrap();
    let more = std::mem::take(&mut *mail.replies.lock().unwrap());
    assert_eq!(more[0], json!({"id":4}));
    assert!(more[1]["error"].as_str().unwrap().contains("Receiving end"));
    browser.reload().unwrap();
    let second = mail.clients.lock().unwrap().pop().unwrap();
    assert_ne!(first.document_id, second.document_id);
    assert_eq!(second.document_id.len(), 32);
    assert!(!send(6, "read"));
    browser.advance_time(16).unwrap();
    assert!((second.message)(json!({"id":6,"message":"async"})));
    browser.navigate("https://example.test/next").unwrap();
    browser.advance_time(16).unwrap();
    assert!(!(second.message)(json!({"id":7,"message":"read"})));
    assert!(browser.back().unwrap());
    assert!((second.message)(json!({"id":8,"message":"async"})));
    browser.pump().unwrap();
    let events = mail.replies.lock().unwrap();
    assert!(!events.iter().any(|message| message["id"] == 6));
    assert!(events.contains(&json!({"active":false})));
    assert!(events.contains(&json!({"active":true})));
    assert!(events.contains(&json!({"id":8,"value":"from promise"})));
}

#[test]
fn messaging_shares_the_extension_router_without_granting_storage() {
    let (mut browser, _) = open("<body></body>", |_| {
        vec![
            script(
                "messenger",
                ScriptTiming::Idle,
                "const data = document.body.dataset;
                 data.access = [typeof chrome.storage, typeof chrome.permissions, typeof window.ceri,
                     typeof chrome.alarms, typeof browser.alarms, typeof chrome.tabs,
                     typeof browser.tabs, chrome.runtime === browser.runtime].join();
                 chrome.runtime.sendMessage({items: ['blue']}).then(reply => {
                     data.promise = [reply.id, reply.message.items[0], reply.count].join();
                 });",
            ),
            script(
                "both",
                ScriptTiming::Idle,
                "chrome.storage.local.set({count: 7}).then(() => {
                     chrome.runtime.sendMessage(chrome.runtime.id, 'read', reply => {
                         document.body.dataset.callback = [reply.id, reply.message, reply.count].join();
                     });
                 });",
            ),
        ]
    });
    browser.pump().unwrap();
    assert_eq!(
        browser.evaluate_script(
            "const data = document.body.dataset;
             [data.access, data.promise, data.callback, typeof window.chrome, typeof window.ceri, typeof window.browser].join('|')"
        ).unwrap(),
        "undefined,undefined,undefined,undefined,undefined,undefined,undefined,true|messenger,blue,0|both,read,7|undefined|undefined|undefined"
    );
}

#[test]
fn messages_without_a_receiver_fail_even_when_storage_is_connected() {
    let (mut browser, _) = open("<body></body>", |_| {
        vec![
            script(
                "settings",
                ScriptTiming::Idle,
                "chrome.runtime.sendMessage('test').catch(error => {
                     document.body.dataset.promise = error.message;
                 });",
            ),
            script(
                "messenger",
                ScriptTiming::Idle,
                "chrome.runtime.sendMessage('bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb', 'test').catch(error => {
                     document.body.dataset.external = error.message;
                 });",
            ),
            script(
                "other",
                ScriptTiming::Idle,
                "const data = document.body.dataset;
                 chrome.runtime.sendMessage('test', () => {
                     data.callback = chrome.runtime.lastError.message;
                     Promise.resolve().then(() => data.after = typeof chrome.runtime.lastError);
                 });",
            ),
        ]
    });
    browser.pump().unwrap();
    let error = "Could not establish connection. Receiving end does not exist.";
    assert_eq!(
        browser
            .evaluate_script(
                "const data = document.body.dataset;
             [data.promise, data.external, data.callback, data.after].join('|')"
            )
            .unwrap(),
        format!("{error}|{error}|{error}|undefined")
    );
}

#[test]
fn storage_is_only_exposed_to_the_authorized_isolated_world() {
    let (mut browser, _) = open("<body></body>", |_| {
        vec![
            script(
                "settings",
                ScriptTiming::Idle,
                "document.body.dataset.allowed = [typeof chrome.storage.local.get,
                     typeof chrome.storage.session.get, typeof window.ceri].join();",
            ),
            script(
                "other",
                ScriptTiming::Idle,
                "document.body.dataset.other = [typeof chrome.storage, typeof window.ceri].join();",
            ),
            ContentScript {
                main_world: true,
                ..script(
                    "settings",
                    ScriptTiming::Idle,
                    "document.body.dataset.main = [typeof window.chrome, typeof window.ceri].join();",
                )
            },
        ]
    });
    assert_eq!(
        browser.evaluate_script(
            "const data = document.body.dataset;
             [data.allowed, data.other, data.main, typeof window.chrome, typeof window.ceri].join('|')"
        ).unwrap(),
        "function,function,undefined|undefined,undefined|undefined,undefined|undefined|undefined"
    );
}

#[test]
fn local_storage_supports_promises_callbacks_and_deferred_change_listeners() {
    let (mut browser, _) = open("<body></body>", |_| {
        vec![script(
            "settings",
            ScriptTiming::Idle,
            "const data = document.body.dataset;
             const local = chrome.storage.local;
             data.changes = '';
             chrome.storage.onChanged.addListener((delta, area) => {
                 data.changes += area + ':' + delta.count.oldValue + '>' + delta.count.newValue + ';';
             });
             function once(delta) {
                 data.first = delta.count.newValue;
                 local.onChanged.removeListener(once);
             }
             local.onChanged.addListener(once);
             local.set({count: 1}).then(result => {
                 data.set = typeof result;
                 const returned = local.get('count', items => {
                     data.callback = items.count;
                     local.set({count: 2}, () => {
                         local.get('count').then(items => data.promise = items.count);
                     });
                 });
                 data.returned = typeof returned;
             });
             data.during = data.changes.length;",
        )]
    });
    for _ in 0..5 {
        browser.pump().unwrap();
    }
    assert_eq!(
        browser.evaluate_script(
            "const data = document.body.dataset;
             [data.during, data.set, data.returned, data.callback, data.promise, data.first, data.changes].join('|')"
        ).unwrap(),
        "0|undefined|undefined|1|2|1|local:0>1;local:1>2;"
    );
}

#[test]
fn storage_commands_and_limits_are_specific_to_the_area() {
    let (mut browser, _) = open("<body></body>", |_| {
        vec![script(
            "areas",
            ScriptTiming::Idle,
            "const data = document.body.dataset;
             const {local, sync, session} = chrome.storage;
             data.limits = [local.QUOTA_BYTES, session.QUOTA_BYTES, sync.QUOTA_BYTES, sync.QUOTA_BYTES_PER_ITEM,
                 sync.MAX_ITEMS, sync.MAX_WRITE_OPERATIONS_PER_MINUTE, sync.MAX_WRITE_OPERATIONS_PER_HOUR,
                 sync.MAX_SUSTAINED_WRITE_OPERATIONS_PER_MINUTE].join();
             async function read(area) {
                 const items = await area.get('name');
                 const keys = await area.getKeys();
                 const bytes = await area.getBytesInUse(keys);
                 const removed = await area.remove('name');
                 data[items.name] = [keys, bytes, typeof removed].join();
             }
             read(local);
             read(sync);
             read(session);
             session.clear().then(result => data.cleared = typeof result);
             sync.clear(() => {
                 data.callback = chrome.runtime.lastError.message;
                 Promise.resolve().then(() => data.after = typeof chrome.runtime.lastError);
             });
             sync.clear().catch(error => data.promise = error.message);",
        )]
    });
    for _ in 0..5 {
        browser.pump().unwrap();
    }
    assert_eq!(
        browser
            .evaluate_script(
                "const d = document.body.dataset;
                 [d.limits, d.local, d.sync, d.session, d.cleared, d.callback, d.after, d.promise].join('|')"
            )
            .unwrap(),
        concat!(
            "10485760,10485760,102400,8192,512,120,1800,1000000|",
            "name,11,undefined|name,10,undefined|name,13,undefined|undefined|",
            "sync is read-only|undefined|sync is read-only"
        )
    );
}

#[test]
fn session_changes_reach_the_area_before_the_generic_listener() {
    let (mut browser, _) = open("<body></body>", |_| {
        vec![script(
            "areas",
            ScriptTiming::Idle,
            "const data = document.body.dataset;
             const {session, onChanged} = chrome.storage;
             data.order = '';
             function first(delta) {
                 data.order += 'area:' + delta.changes.newValue;
                 delta.changes.newValue = 'edited';
                 session.onChanged.removeListener(first);
             }
             onChanged.addListener((delta, area) => data.order += ',' + area + ':' + delta.changes.newValue);
             session.onChanged.addListener(first);
             session.set({area: 'session', changes: 'a'}, () => data.saved = 'yes');
             session.set({area: 'session', changes: 'b'});",
        )]
    });
    browser.pump().unwrap();
    assert_eq!(
        browser
            .evaluate_script(
                "const data = document.body.dataset; [data.saved, data.order].join('|')"
            )
            .unwrap(),
        "yes|area:a,session:a,session:b"
    );
}

#[test]
fn a_content_script_cannot_override_a_denied_session_read() {
    let (mut browser, _) = open("<body></body>", |_| {
        vec![script(
            "settings",
            ScriptTiming::Idle,
            "const data = document.body.dataset;
             const session = chrome.storage.session;
             session.get('theme', () => {
                 data.error = chrome.runtime.lastError.message;
                 Promise.resolve().then(() => data.after = typeof chrome.runtime.lastError);
             });
             session.get('theme').catch(e => data.rejected = e.message);
             session.setAccessLevel({accessLevel: 'TRUSTED_AND_UNTRUSTED_CONTEXTS'})
                 .catch(e => data.denied = e.message);",
        )]
    });
    browser.pump().unwrap();
    assert_eq!(
        browser.evaluate_script(
            "const d = document.body.dataset; [d.error, d.after, d.rejected, d.denied].join('|')"
        ).unwrap(),
        "Requires a trusted context|undefined|Requires a trusted context|Requires a trusted context"
    );
}

#[test]
fn area_change_events_handle_wrapped_and_legacy_storage_keys() {
    let (mut browser, _) = open("<body></body>", |_| {
        vec![
            script(
                "areas",
                ScriptTiming::Idle,
                "const data = document.body.dataset;
                 const {local, sync, onChanged} = chrome.storage;
                 data.all = data.sync = data.local = '';
                 function synced(delta) {
                     data.sync += delta.changes.newValue;
                     sync.onChanged.removeListener(synced);
                 }
                 sync.onChanged.addListener(synced);
                 sync.set({area: 'local', changes: 'a'});
                 local.onChanged.addListener(delta => data.local += delta.changes.newValue);
                 onChanged.addListener((delta, area) => data.all += area + ':' + delta.area.newValue + ';');
                 local.set({area: 'sync', changes: 'b'});
                 sync.set({area: 'local', changes: 'c'});",
            ),
            script(
                "legacy",
                ScriptTiming::Idle,
                "chrome.storage.onChanged.addListener((delta, area) => {
                     document.body.dataset.legacy = [area, delta.area.newValue, delta.changes.newValue].join();
                 });
                 chrome.storage.local.set({area: 'sync', changes: 'd'});",
            ),
        ]
    });
    browser.pump().unwrap();
    assert_eq!(
        browser
            .evaluate_script(
                "const d = document.body.dataset; [d.all, d.sync, d.local, d.legacy].join('|')"
            )
            .unwrap(),
        "sync:local;local:sync;sync:local;|a|b|local,sync,d"
    );
}

#[test]
fn storage_errors_reject_promises_and_scope_last_error_to_the_callback() {
    let (mut browser, _) = open("<body></body>", |_| {
        vec![script(
            "settings",
            ScriptTiming::Idle,
            "const data = document.body.dataset;
             const local = chrome.storage.local;
             local.clear(() => {
                 data.callback = chrome.runtime.lastError.message;
                 Promise.resolve().then(() => data.after = typeof chrome.runtime.lastError);
             });
             local.clear().catch(error => {
                 data.promise = error.message + ':' + typeof chrome.runtime.lastError;
             });",
        )]
    });
    browser.pump().unwrap();
    assert_eq!(
        browser
            .evaluate_script(
                "const data = document.body.dataset;
             [data.callback, data.after, data.promise].join('|')"
            )
            .unwrap(),
        "storage is read-only|undefined|storage is read-only:undefined"
    );
}

#[test]
fn an_extension_can_keep_a_detached_node_until_it_is_reattached() {
    let (mut browser, _) = open(
        "<body><p>kept</p><script>document.querySelector('p').remove()</script></body>",
        |_| {
            vec![
                script(
                    "first",
                    ScriptTiming::Start,
                    "new MutationObserver(records => {
                    for (const record of records) {
                        for (const node of record.removedNodes) {
                            if (node.nodeName === 'P') window.saved = node;
                        }
                    }
                }).observe(document, {subtree:true, childList:true})",
                ),
                script(
                    "first",
                    ScriptTiming::Idle,
                    "setTimeout(() => document.body.appendChild(window.saved), 1)",
                ),
            ]
        },
    );
    assert_eq!(
        browser
            .evaluate_script("document.querySelector('p').textContent")
            .unwrap(),
        "kept"
    );
}

#[derive(Default)]
struct NavigationLog(std::sync::Mutex<Vec<(&'static str, serde_json::Value)>>);

impl ContentScripts for NavigationLog {
    fn revision(&self) -> u64 {
        7
    }

    fn for_page(&self, _: &AppUrl) -> (u64, Vec<ContentScript>) {
        (self.revision(), vec![])
    }

    fn injection_manifest(
        &self,
        id: &str,
        url: &AppUrl,
        revision: u64,
    ) -> Option<serde_json::Value> {
        (id == PACKAGE && revision == self.revision() && url.host() != "blocked.test")
            .then(|| serde_json::json!({"manifest_version":3,"name":"Frames","version":"1"}))
    }

    fn navigation_revision(&self) -> Option<u64> {
        Some(self.revision())
    }

    fn on_navigation(&self, revision: u64, name: &'static str, detail: serde_json::Value) {
        assert_eq!(revision, self.revision());
        self.0.lock().unwrap().push((name, detail));
    }
}

impl NavigationLog {
    fn take(&self) -> Vec<(&'static str, serde_json::Value)> {
        std::mem::take(&mut *self.0.lock().unwrap())
    }
}

#[test]
fn extension_navigation_tracks_history_without_mistaking_it_for_a_new_document() {
    let events = Arc::new(NavigationLog::default());
    let mut browser =
        Browser::with_resource_provider(ResourceBundle::default(), Rc::new(Site("<p>first</p>")))
            .with_web_mode(true)
            .with_content_scripts(events.clone());
    browser.navigate("https://example.test/").unwrap();
    browser.advance_time(16).unwrap();
    let load = events.take();
    assert_eq!(
        load.iter().map(|(name, _)| *name).collect::<Vec<_>>(),
        [
            "onBeforeNavigate",
            "onCommitted",
            "onDOMContentLoaded",
            "onCompleted"
        ]
    );
    assert!(load[0].1.get("documentId").is_none());
    let id = load[1].1["documentId"].as_str().unwrap();
    assert_eq!(id.len(), 32);
    assert_eq!(load[1].1["transitionType"], "typed");
    for (_, detail) in &load[1..] {
        assert_eq!(detail["frameId"], 0);
        assert_eq!(detail["parentFrameId"], -1);
        assert_eq!(detail["documentId"], id);
        assert_eq!(detail["url"], "https://example.test/");
    }
    browser.evaluate_script("history.pushState({},'', '/other#one');history.replaceState({},'', '/edited#two');location.hash='more'").unwrap();
    browser.advance_time(16).unwrap();
    assert!(browser.back().unwrap());
    assert!(browser.back().unwrap());
    let history = events.take();
    assert_eq!(
        history.iter().map(|(name, _)| *name).collect::<Vec<_>>(),
        [
            "onHistoryStateUpdated",
            "onHistoryStateUpdated",
            "onReferenceFragmentUpdated",
            "onReferenceFragmentUpdated",
            "onHistoryStateUpdated"
        ]
    );
    assert!(history.iter().all(|(_, d)| d["documentId"] == id));
    assert_eq!(history[0].1["url"], "https://example.test/other#one");
    assert_eq!(history[2].1["url"], "https://example.test/edited#more");
    assert_eq!(
        history[3].1["transitionQualifiers"],
        serde_json::json!(["forward_back"])
    );
    browser.reload().unwrap();
    browser.advance_time(16).unwrap();
    let reload = events.take();
    let committed = &reload
        .iter()
        .find(|(name, _)| *name == "onCommitted")
        .unwrap()
        .1;
    assert_ne!(committed["documentId"], id);
    assert_eq!(committed["transitionType"], "reload");
}

#[test]
fn extension_navigation_restores_a_cached_document_without_repeating_dom_ready() {
    let events = Arc::new(NavigationLog::default());
    let mut browser =
        Browser::with_resource_provider(ResourceBundle::default(), Rc::new(Site("<p>first</p>")))
            .with_web_mode(true)
            .with_content_scripts(events.clone());
    browser.navigate("https://example.test/").unwrap();
    browser.advance_time(16).unwrap();
    let first = events.take();
    browser.navigate("https://other.test/").unwrap();
    browser.advance_time(16).unwrap();
    events.take();
    assert!(browser.back().unwrap());
    browser.advance_time(16).unwrap();
    let restored = events.take();
    assert_eq!(
        restored.iter().map(|(name, _)| *name).collect::<Vec<_>>(),
        ["onBeforeNavigate", "onCommitted", "onCompleted"]
    );
    assert_eq!(restored[1].1["documentId"], first[1].1["documentId"]);
    assert_eq!(
        restored[1].1["transitionQualifiers"],
        serde_json::json!(["forward_back"])
    );
}

#[test]
fn extension_navigation_follows_local_foreign_and_nested_frame_lifetimes() {
    struct Frames;
    impl ResourceProvider for Frames {
        fn provide(&self, url: &AppUrl) -> Result<Option<Resource>, NavigationError> {
            let html = match url.path() {
                "/" => {
                    r#"<main><iframe id="local" src="/child"></iframe><iframe src="https://other.test/next"></iframe><iframe srcdoc="<p>inline"></iframe></main>"#
                }
                "/child" => r#"<iframe src="/nested"></iframe>"#,
                _ => "<p>loaded</p>",
            };
            Ok(Some(Resource::new("text/html", html.as_bytes())))
        }
    }
    let events = Arc::new(NavigationLog::default());
    let mut browser = Browser::with_resource_provider(ResourceBundle::default(), Rc::new(Frames))
        .with_web_mode(true)
        .with_content_scripts(events.clone());
    browser.navigate("https://example.test/").unwrap();
    for _ in 0..8 {
        browser.advance_time(16).unwrap();
    }
    let log = events.take();
    let names = |url: &str| {
        log.iter()
            .filter(|(_, d)| d["url"] == url)
            .map(|(name, _)| *name)
            .collect::<Vec<_>>()
    };
    let commit = |url: &str| {
        &log.iter()
            .find(|(n, d)| *n == "onCommitted" && d["url"] == url)
            .unwrap()
            .1
    };
    for url in [
        "https://example.test/",
        "https://example.test/child",
        "https://example.test/nested",
        "https://other.test/next",
        "about:srcdoc",
    ] {
        assert_eq!(
            names(url),
            [
                "onBeforeNavigate",
                "onCommitted",
                "onDOMContentLoaded",
                "onCompleted"
            ],
            "{url}: {log:?}"
        );
    }
    assert_eq!(log[1].0, "onCommitted");
    assert_eq!(log[1].1["frameId"], 0);
    assert_eq!(log.last().unwrap().0, "onCompleted");
    assert_eq!(log.last().unwrap().1["frameId"], 0);
    let child = commit("https://example.test/child");
    let top = commit("https://example.test/");
    assert_eq!(child["parentDocumentId"], top["documentId"]);
    assert_eq!(
        commit("https://other.test/next")["parentDocumentId"],
        top["documentId"]
    );
    assert_eq!(
        commit("https://example.test/nested")["parentDocumentId"],
        child["documentId"]
    );
    let nested = commit("https://example.test/nested");
    assert_eq!(child["parentFrameId"], 0);
    assert_eq!(child["transitionType"], "auto_subframe");
    assert_eq!(nested["parentFrameId"], child["frameId"]);
    assert_ne!(nested["documentId"], child["documentId"]);
    browser
        .evaluate_script(
            "frames[0].history.pushState({},'', '/update');frames[0].location.hash='anchor'",
        )
        .unwrap();
    browser.advance_time(16).unwrap();
    let changes = events.take();
    assert_eq!(
        changes.iter().map(|(n, _)| *n).collect::<Vec<_>>(),
        ["onHistoryStateUpdated", "onReferenceFragmentUpdated"]
    );
    assert!(
        changes
            .iter()
            .all(|(_, d)| d["documentId"] == child["documentId"])
    );
    browser
        .evaluate_script("document.getElementById('local').remove()")
        .unwrap();
    browser.advance_time(16).unwrap();
    assert!(
        events
            .take()
            .iter()
            .any(|(n, d)| *n == "discard" && d["frameId"] == child["frameId"])
    );
}

#[test]
fn extension_navigation_ends_a_missing_page_with_a_single_error() {
    struct Missing;
    impl ResourceProvider for Missing {
        fn provide(&self, url: &AppUrl) -> Result<Option<Resource>, NavigationError> {
            if url.path() == "/empty" {
                return Err(NavigationError::EmptyResponse);
            }
            Ok(None)
        }
    }
    let events = Arc::new(NavigationLog::default());
    let mut browser = Browser::with_resource_provider(ResourceBundle::default(), Rc::new(Missing))
        .with_web_mode(true)
        .with_content_scripts(events.clone());
    let _ = browser.navigate("https://example.test/unavailable");
    browser.advance_time(16).unwrap();
    let log = events.take();
    assert_eq!(
        log.iter().map(|(n, _)| *n).collect::<Vec<_>>(),
        ["onBeforeNavigate", "onErrorOccurred"]
    );
    assert_eq!(log[1].1["url"], "https://example.test/unavailable");
    assert_eq!(log[1].1["error"], "net::ERR_FILE_NOT_FOUND");
    assert_eq!(
        browser.navigate("https://example.test/empty").unwrap(),
        NavigationStatus::ErrorPage { status: 503 }
    );
    let log = events.take();
    assert_eq!(log.len(), 2);
    assert_eq!(log[1].1["error"], "net::ERR_EMPTY_RESPONSE");
}

#[test]
fn extension_navigation_identifies_the_document_that_opens_a_tab() {
    use ceri_engine::{LinkOpener, WindowLine, WindowRequest};
    use std::cell::RefCell;

    #[derive(Default)]
    struct Opened(RefCell<Vec<(String, String)>>);

    impl LinkOpener for Opened {
        fn open(&self, _: &str) {
            panic!("missing source document")
        }

        fn opens_windows(&self) -> bool {
            true
        }

        fn open_from(&self, document: Option<&str>, url: &str, _: OpenIn) {
            self.0
                .borrow_mut()
                .push((url.into(), document.unwrap().into()));
        }

        fn open_window_from(&self, document: Option<&str>, request: &WindowRequest, _: WindowLine) {
            self.open_from(document, &request.url, OpenIn::Tab);
        }
    }

    let events = Arc::new(NavigationLog::default());
    let opened = Rc::new(Opened::default());
    let site = Site(
        r#"<a id="open" href="/via-link" target="_blank">Open</a>
        <iframe srcdoc="<script>open('https://example.test/from-frame', '_blank')</script>"></iframe>"#,
    );
    let mut browser = Browser::with_resource_provider(ResourceBundle::default(), Rc::new(site))
        .with_web_mode(true)
        .with_link_opener(opened.clone())
        .with_content_scripts(events.clone());
    browser.navigate("https://example.test/").unwrap();
    browser.advance_time(16).unwrap();
    browser
        .evaluate_script("document.getElementById('open').click()")
        .unwrap();
    browser.advance_time(16).unwrap();
    browser
        .evaluate_script("open('/button', '_blank')")
        .unwrap();
    browser.advance_time(16).unwrap();
    let log = events.take();
    let document = |url: &str| {
        log.iter()
            .find(|(name, data)| *name == "onCommitted" && data["url"] == url)
            .unwrap()
            .1["documentId"]
            .as_str()
            .unwrap()
            .to_owned()
    };
    assert_eq!(
        opened.0.take(),
        [
            (
                "https://example.test/from-frame".into(),
                document("about:srcdoc")
            ),
            (
                "https://example.test/via-link".into(),
                document("https://example.test/")
            ),
            (
                "https://example.test/button".into(),
                document("https://example.test/")
            ),
        ]
    );
}

#[test]
fn an_embedded_script_does_not_give_the_page_its_extension_resources() {
    struct Pages;
    impl ResourceProvider for Pages {
        fn provide(&self, url: &AppUrl) -> Result<Option<Resource>, NavigationError> {
            let html = if url.host() == "example.test" {
                r#"<script>var messages=[];addEventListener('message', e=>messages.push(e.data))</script>
                   <iframe src="https://other.test/next"></iframe>"#
            } else {
                r#"<script>
                    fetch('chrome-extension://aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa/file.txt')
                      .then(()=>parent.postMessage('page read','*'),()=>parent.postMessage('page denied','*'));
                </script>"#
            };
            Ok(Some(Resource::new("text/html", html.as_bytes())))
        }
    }
    impl ContentScripts for Pages {
        fn revision(&self) -> u64 {
            1
        }
        fn navigation_revision(&self) -> Option<u64> {
            Some(1)
        }
        fn for_page(&self, _: &AppUrl) -> (u64, Vec<ContentScript>) {
            (1, vec![])
        }
        fn for_child(&self, _: &AppUrl, _: &AppUrl, _: &str, _: u64) -> Vec<ContentScript> {
            vec![script(
                PACKAGE,
                ScriptTiming::End,
                r#"
                fetch(chrome.runtime.getURL("file.txt")).then(r=>r.text()).then(v=>parent.postMessage(v,'*'));
            "#,
            )]
        }
        fn resource(&self, document: &AppUrl, revision: u64, address: &str) -> Option<Resource> {
            assert_eq!(document.host(), "other.test");
            assert_eq!(revision, 1);
            assert_eq!(address, format!("chrome-extension://{PACKAGE}/file.txt"));
            Some(Resource::new("text/plain", b"extension read"))
        }
    }
    let mut browser = Browser::with_resource_provider(Default::default(), Rc::new(Pages))
        .with_web_mode(true)
        .with_content_scripts(Arc::new(Pages));
    browser.navigate("https://example.test/").unwrap();
    for _ in 0..8 {
        browser.advance_time(16).unwrap();
    }
    assert_eq!(
        browser
            .evaluate_script("messages.sort().join(',')")
            .unwrap(),
        "extension read,page denied"
    );
}

#[test]
fn extension_styles_are_scoped_to_the_matching_document() {
    struct Styles;
    fn style(width: u32) -> ContentScript {
        ContentScript {
            js: vec![],
            css: vec![format!("body {{ padding-right: {width}px !important }}")],
            ..script("reader", ScriptTiming::Start, "")
        }
    }
    impl ContentScripts for Styles {
        fn for_page(&self, _: &AppUrl) -> (u64, Vec<ContentScript>) {
            (1, vec![style(31)])
        }
        fn revision(&self) -> u64 {
            1
        }
        fn navigation_revision(&self) -> Option<u64> {
            Some(self.revision())
        }
        fn for_child(
            &self,
            _: &AppUrl,
            site: &AppUrl,
            address: &str,
            _: u64,
        ) -> Vec<ContentScript> {
            if site.path() == "/next" && address == site.to_string() {
                vec![style(17)]
            } else {
                Vec::new()
            }
        }
    }
    let html = r#"<iframe src="/next"></iframe><iframe srcdoc="<style>body{color:red}</style><body>inline"></iframe>"#;
    let mut browser = Browser::with_resource_provider(Default::default(), Rc::new(Site(html)))
        .with_web_mode(true)
        .with_content_scripts(Arc::new(Styles));
    browser.navigate("https://example.test/").unwrap();
    let widths = "[document,frames[0].document,frames[1].document].map(d=>getComputedStyle(d.body).paddingRight).join(',')";
    for _ in 0..4 {
        browser.advance_time(16).unwrap();
    }
    assert_eq!(browser.evaluate_script(widths).unwrap(), "31px,17px,0px");
    browser.evaluate_script("frames[0].document.head.appendChild(document.createElement('style')).textContent = 'body{color:green}'").unwrap();
    assert_eq!(browser.evaluate_script(widths).unwrap(), "31px,17px,0px");
    browser
        .evaluate_script("document.querySelector('iframe').srcdoc = '<body>second'")
        .unwrap();
    for _ in 0..4 {
        browser.advance_time(16).unwrap();
    }
    assert_eq!(browser.evaluate_script(widths).unwrap(), "31px,0px,0px");
}

#[test]
fn isolated_children_hear_their_own_events_and_messages_with_local_window_identity() {
    struct Listener;
    impl ContentScripts for Listener {
        fn for_page(&self, _: &AppUrl) -> (u64, Vec<ContentScript>) {
            (1, vec![])
        }
        fn revision(&self) -> u64 {
            1
        }
        fn navigation_revision(&self) -> Option<u64> {
            Some(1)
        }
        fn for_child(&self, _: &AppUrl, _: &AppUrl, _: &str, _: u64) -> Vec<ContentScript> {
            vec![script(
                "listen",
                ScriptTiming::Start,
                r#"
                const doc=document, data=doc.documentElement.dataset;
                data.seen='';
                document.addEventListener('readystatechange', e => {
                    if (e.target===doc && e.currentTarget===doc) data.seen+=document.readyState+' ';
                });
                window.addEventListener('DOMContentLoaded', e=>{
                    if (e.currentTarget===window && e.target===doc) data.seen+='dom ';
                });
                window.addEventListener('load',e=>{
                    if (e.currentTarget===window && e.target===doc) data.seen+='load ';
                });
                window.addEventListener('message',e=>{
                    if (e.source===parent && e.origin===location.origin) {
                        data.seen+=e.data.key;
                        e.data.key='local';
                        e.source.postMessage(data.seen,'*');
                    }
                });
            "#,
            )]
        }
    }
    let html = r#"<script>
        var replies=[];
        window.onmessage=e=>replies.push([e.source===frames[0], e.data].join(':'));
        </script>
        <iframe src="/next"></iframe><iframe srcdoc="<body>sibling"></iframe>"#;
    let mut browser = Browser::with_resource_provider(Default::default(), Rc::new(Site(html)))
        .with_web_mode(true)
        .with_content_scripts(Arc::new(Listener));
    browser.navigate("https://example.test/").unwrap();
    for _ in 0..4 {
        browser.advance_time(16).unwrap();
    }
    let seen = "Array.from(document.querySelectorAll('iframe'),f=>f.contentDocument.documentElement.dataset.seen).join(',')";
    let steps = "interactive dom complete load ";
    assert_eq!(browser.evaluate_script(seen).unwrap(), [steps; 2].join(","));
    browser
        .evaluate_script("frames[0].postMessage({key:'sent'},location.origin)")
        .unwrap();
    for _ in 0..4 {
        browser.advance_time(16).unwrap();
    }
    assert_eq!(
        browser.evaluate_script("replies.join()").unwrap(),
        format!("true:{steps}sent")
    );
    assert_eq!(
        browser.evaluate_script(seen).unwrap(),
        format!("{steps}sent,{steps}")
    );
}

#[test]
fn blank_frame_scripts_start_before_parent_access_and_do_not_repeat_on_open() {
    struct Early;
    impl ContentScripts for Early {
        fn for_page(&self, _: &AppUrl) -> (u64, Vec<ContentScript>) {
            (1, vec![])
        }
        fn revision(&self) -> u64 {
            1
        }
        fn navigation_revision(&self) -> Option<u64> {
            Some(1)
        }
        fn for_child(&self, _: &AppUrl, _: &AppUrl, url: &str, _: u64) -> Vec<ContentScript> {
            if url != "about:blank" {
                return vec![];
            }
            let mut first = script(
                "first",
                ScriptTiming::Start,
                r#"
                globalThis.starts=(globalThis.starts||0)+1;
                parent.events.push("start " + document.readyState);
                if (parent.chain && parent.chain < 12) {
                    parent.chain++;
                    parent.document.body.append(parent.document.createElement("iframe"));
                }
            "#,
            );
            first.main_world = true;
            let mut last = script(
                "first",
                ScriptTiming::Idle,
                "parent.events.push('idle ' + starts)",
            );
            last.main_world = true;
            vec![first, last]
        }
    }
    let html = r#"<script>var events=[]</script><iframe id="box"></iframe>
        <script>
          events.push("parent");
          var doc=document.getElementById("box").contentDocument;
          events.push("access " + doc.defaultView.starts + " " + doc.readyState);
          doc.open();
          doc.write("<script>parent.events.push('inline ' + globalThis.starts)<\/script>");
          doc.close();
        events.push("closed " + doc.readyState);
        </script>"#;
    let mut browser = Browser::with_resource_provider(Default::default(), Rc::new(Site(html)))
        .with_web_mode(true)
        .with_content_scripts(Arc::new(Early));
    browser.navigate("https://example.test/").unwrap();
    for _ in 0..5 {
        browser.advance_time(16).unwrap();
    }
    assert_eq!(
        browser.evaluate_script("events.join(',')").unwrap(),
        "start loading,parent,access 1 interactive,inline 1,closed complete,idle 1"
    );
    assert!(
        browser.console_logs().is_empty(),
        "{:?}",
        browser.console_logs()
    );
    browser
        .evaluate_script(
            r#"
        events.length=0;
        var chain=1;
        const frame=document.createElement("iframe");
        document.body.append(frame);
        events.push("parent");
        frame.remove();
    "#,
        )
        .unwrap();
    assert_eq!(
        browser.evaluate_script("events.join(',')").unwrap(),
        "start loading,parent"
    );
    for _ in 0..12 {
        browser.advance_time(16).unwrap();
    }
    assert_eq!(browser.evaluate_script("chain").unwrap(), "12");
    assert_eq!(
        browser
            .evaluate_script("events.filter(x=>x==='idle 1').length")
            .unwrap(),
        "11"
    );
    assert!(
        browser.console_logs().is_empty(),
        "{:?}",
        browser.console_logs()
    );
}

#[test]
fn written_documents_keep_their_world_and_expose_the_callers_address() {
    struct Early;
    impl ContentScripts for Early {
        fn for_page(&self, _: &AppUrl) -> (u64, Vec<ContentScript>) {
            (1, vec![])
        }
        fn revision(&self) -> u64 {
            1
        }
        fn navigation_revision(&self) -> Option<u64> {
            Some(1)
        }
        fn for_child(&self, _: &AppUrl, _: &AppUrl, _: &str, _: u64) -> Vec<ContentScript> {
            vec![script(
                "listen",
                ScriptTiming::Start,
                r#"
                const oldLocation = location, root = document;
                root.addEventListener("test",()=>root.body.setAttribute("listener","old"));
                window.addEventListener("test",()=>root.body.setAttribute("window","old"));
                setTimeout(()=>root.body.setAttribute("seen",[root===document,oldLocation===location,oldLocation.href,root.URL].join(" ")),150);
            "#,
            )]
        }
    }

    let mut browser=Browser::with_resource_provider(Default::default(),Rc::new(Site(
        r#"<body><iframe></iframe><iframe srcdoc="<body>inline"></iframe><iframe src="/next?old#here"></iframe>"#,
    ))).with_web_mode(true).with_content_scripts(Arc::new(Early));
    browser.navigate("https://example.test/?abc#top").unwrap();
    for _ in 0..4 {
        browser.advance_time(15).unwrap();
    }
    assert_eq!(
        browser
            .evaluate_script(
                r#"
        Array.from(document.querySelectorAll('iframe'),f=>{
            const w=f.contentWindow,d=w.document,loc=w.location; w.eval('void 0');
            d.open();
            d.write('<!doctype html><body>fresh</body>');
            d.close();
            d.dispatchEvent(new Event('test'));
            w.dispatchEvent(new Event('test'));
            return [d.URL,loc===w.location,loc.pathname,loc.search,loc.hash].join(' ');
        }).join('|')
    "#
            )
            .unwrap(),
        ["https://example.test/?abc true / ?abc "; 3].join("|")
    );

    browser.advance_time(250).unwrap();
    assert_eq!(browser.evaluate_script(r#"
        Array.from(document.querySelectorAll('iframe'),f=>{
            const b=f.contentDocument.body;
            return [b.hasAttribute("listener"),b.hasAttribute("window"),b.getAttribute("seen")].join(' ');
        }).join('|')
    "#).unwrap(),["false false true true https://example.test/?abc https://example.test/?abc";3].join("|"));
    assert!(
        browser.console_logs().is_empty(),
        "{:?}",
        browser.console_logs()
    );
}

#[test]
fn a_departing_child_finishes_only_the_scripts_its_window_can_still_run() {
    struct Change(ScriptTiming);
    impl ContentScripts for Change {
        fn revision(&self) -> u64 {
            1
        }
        fn navigation_revision(&self) -> Option<u64> {
            Some(1)
        }
        fn for_page(&self, _: &AppUrl) -> (u64, Vec<ContentScript>) {
            (1, vec![])
        }
        fn for_child(&self, _: &AppUrl, _: &AppUrl, url: &str, _: u64) -> Vec<ContentScript> {
            if !url.ends_with("/next") {
                return vec![];
            }
            let mut first = script(
                "reader",
                self.0,
                r#"
                var record=parent.events;
                record.push(document.readyState);
                document.addEventListener("DOMContentLoaded",()=>record.push("parsed"));
                if (parent.removeChildFrame) frameElement.remove();
                else frameElement.srcdoc="<p>second</p>";
                record.push(document.readyState);
            "#,
            );
            first.js.push("record.push('next')".into());
            first.main_world = true;
            let mut last = script("reader", ScriptTiming::Idle, "record.push('idle')");
            last.main_world = true;
            vec![first, last]
        }
    }
    for (timing, remove, expected) in [
        (ScriptTiming::Start, true, "loading,complete"),
        (ScriptTiming::Start, false, "loading,complete,next"),
        (ScriptTiming::End, true, "interactive,complete"),
        (ScriptTiming::End, false, "interactive,complete,next,idle"),
    ] {
        let html = if remove {
            r#"<script>var events=[],removeChildFrame=true</script><iframe src="/next"></iframe>"#
        } else {
            r#"<script>var events=[]</script><iframe src="/next"></iframe>"#
        };
        let mut browser = Browser::with_resource_provider(Default::default(), Rc::new(Site(html)))
            .with_web_mode(true)
            .with_content_scripts(Arc::new(Change(timing)));
        browser.navigate("https://example.test/").unwrap();
        for _ in 0..5 {
            browser.advance_time(16).unwrap();
        }
        assert_eq!(
            browser.evaluate_script("events.join(',')").unwrap(),
            expected
        );
        assert!(
            browser.console_logs().is_empty(),
            "{:?}",
            browser.console_logs()
        );
    }
}

#[test]
fn automatic_scripts_follow_each_child_document_and_keep_their_own_globals() {
    struct Frames;
    impl ContentScripts for Frames {
        fn for_page(&self, _: &AppUrl) -> (u64, Vec<ContentScript>) {
            (self.revision(), vec![])
        }
        fn revision(&self) -> u64 {
            3
        }
        fn navigation_revision(&self) -> Option<u64> {
            Some(self.revision())
        }
        fn for_child(
            &self,
            top: &AppUrl,
            site: &AppUrl,
            address: &str,
            revision: u64,
        ) -> Vec<ContentScript> {
            assert_eq!(top.to_string(), "https://example.test/");
            assert_eq!(revision, self.revision());
            if address.starts_with("about:") {
                assert_eq!(site.to_string(), "https://example.test/");
            } else {
                assert_eq!(site.to_string(), address);
            }
            if site.host() == "excluded.test" {
                return Vec::new();
            }
            let mut main = script(
                "reader",
                ScriptTiming::End,
                "document.documentElement.dataset.phase += '/' + typeof globalThis.privateCount",
            );
            main.main_world = true;
            vec![
                script(
                    "reader",
                    ScriptTiming::Start,
                    r#"
                   globalThis.privateCount=(globalThis.privateCount || 0) + 1;
                   document.documentElement.dataset.phase=[
                      document.readyState,!!document.body,chrome.runtime.id,privateCount
                   ].join(':');
                "#,
                ),
                script(
                    "reader",
                    ScriptTiming::End,
                    r#"
                   document.documentElement.dataset.phase += '/' + document.readyState + ':' + !!document.body;
                "#,
                ),
                main,
                script(
                    "reader",
                    ScriptTiming::Idle,
                    r#"
                   document.documentElement.dataset.phase += '/' + document.readyState + ':' + privateCount;
                   parent.postMessage(document.documentElement.dataset.phase, '*');
                "#,
                ),
            ]
        }
    }
    let html = r#"<script>var replies=[];addEventListener('message',e=>replies.push(e.data))</script>
        <iframe src="/next"></iframe><iframe srcdoc="<p>inline</p>"></iframe>
        <iframe></iframe><iframe src="https://other.test/next"></iframe>
        <iframe src="https://excluded.test/next"></iframe>"#;
    let mut browser = Browser::with_resource_provider(Default::default(), Rc::new(Site(html)))
        .with_web_mode(true)
        .with_content_scripts(Arc::new(Frames));
    browser.navigate("https://example.test/").unwrap();
    let expected = "loading:false:reader:1/interactive:true/undefined/interactive:1";
    for _ in 0..8 {
        browser.advance_time(16).unwrap();
    }
    assert_eq!(
        browser
            .evaluate_script("typeof document.documentElement.dataset.phase")
            .unwrap(),
        "undefined"
    );
    assert_eq!(browser.evaluate_script("Array.from(document.querySelectorAll('iframe')).slice(0,3).map(f=>f.contentDocument.documentElement.dataset.phase).join(',')").unwrap(),[expected;3].join(","));
    assert_eq!(
        browser.evaluate_script("replies.join(',')").unwrap(),
        [expected; 4].join(",")
    );
    browser
        .evaluate_script("document.querySelector('iframe').srcdoc = '<body>second'")
        .unwrap();
    for _ in 0..8 {
        browser.advance_time(16).unwrap();
    }
    assert_eq!(
        browser.evaluate_script("replies.join(',')").unwrap(),
        [expected; 5].join(",")
    );
}

#[test]
fn extension_injection_targets_live_documents_across_frame_boundaries() {
    struct Pages;
    impl ResourceProvider for Pages {
        fn provide(&self, url: &AppUrl) -> Result<Option<Resource>, NavigationError> {
            let html = match url.path() {
                "/" => {
                    r#"<iframe id="own" src="/child"></iframe><iframe src="https://other.test/next"></iframe><iframe srcdoc="<p>inline"></iframe><iframe></iframe><iframe src="https://blocked.test/no"></iframe>"#
                }
                "/child" => r#"<iframe src="/nested"></iframe>"#,
                _ => "<p>initial</p>",
            };
            Ok(Some(Resource::new("text/html", html.as_bytes())))
        }
    }
    let events = Arc::new(NavigationLog::default());
    let mut browser = Browser::with_resource_provider(Default::default(), Rc::new(Pages))
        .with_web_mode(true)
        .with_content_scripts(events.clone());
    browser.navigate("https://example.test/").unwrap();
    for _ in 0..8 {
        browser.advance_time(16).unwrap();
    }
    let mut frames = events
        .take()
        .into_iter()
        .filter(|(name, _)| *name == "onCommitted")
        .map(|(_, item)| ceri_engine::ScriptFrame {
            frame_id: item["frameId"].as_u64().unwrap() as u32,
            document_id: item["documentId"].as_str().unwrap().into(),
            url: item["url"].as_str().unwrap().into(),
        })
        .collect::<Vec<_>>();
    assert_eq!(frames.len(), 7);
    let execute = |browser: &mut Browser,
                   main_world: bool,
                   frames: &[ceri_engine::ScriptFrame],
                   source: &str| {
        let (send, receive) = std::sync::mpsc::channel();
        let mut request = injection(source);
        request.revision = 7;
        request.main_world = main_world;
        browser.inject_frames(request, frames.to_vec(), move |reply| {
            send.send(reply).unwrap()
        });
        for _ in 0..4 {
            browser.advance_time(16).unwrap();
        }
        let result = receive.try_recv().expect("frame replies")?;
        serde_json::from_str::<serde_json::Value>(&result).map_err(|error| error.to_string())
    };
    assert!(execute(&mut browser, true, &frames, "window.ran=true").is_err());
    assert_eq!(browser.evaluate_script("typeof ran").unwrap(), "undefined");
    frames.retain(|f| !f.url.contains("blocked.test"));
    let isolated = execute(&mut browser, false, &frames,
        "globalThis.seen = 3; document.body.dataset.test=String(location.href); Promise.resolve([location.href, window===top, chrome.runtime.id])").unwrap();
    let main = execute(
        &mut browser,
        true,
        &frames,
        "[document.body.dataset.test, typeof globalThis.seen, location.href]",
    )
    .unwrap();
    let second = execute(&mut browser, false, &frames, "++globalThis.seen").unwrap();
    for (i, frame) in frames.iter().enumerate() {
        for values in [&isolated, &main, &second] {
            assert_eq!(values[i]["frameId"], frame.frame_id, "{values}");
            assert_eq!(values[i]["documentId"], frame.document_id);
        }
        assert_eq!(
            isolated[i]["result"],
            serde_json::json!([frame.url, frame.frame_id == 0, PACKAGE]),
            "{isolated}"
        );
        assert_eq!(
            main[i]["result"],
            serde_json::json!([frame.url, "undefined", frame.url]),
            "{main}"
        );
        assert_eq!(second[i]["result"], 4);
    }
    let mut stale = frames.clone();
    stale[1].url.push_str("#different");
    assert!(execute(&mut browser, false, &stale, "++globalThis.seen").is_err());
    let child = frames
        .iter()
        .find(|frame| frame.url.ends_with("/child"))
        .unwrap();
    browser
        .evaluate_script("document.getElementById('own').src='/replacement'")
        .unwrap();
    for _ in 0..4 {
        browser.advance_time(16).unwrap();
    }
    let (_, committed) = events
        .take()
        .into_iter()
        .find(|(name, item)| {
            *name == "onCommitted" && item["url"] == "https://example.test/replacement"
        })
        .expect("replacement loaded");
    assert_eq!(committed["frameId"], child.frame_id);
    assert_ne!(committed["documentId"], child.document_id);
    let replacement = ceri_engine::ScriptFrame {
        frame_id: child.frame_id,
        document_id: committed["documentId"].as_str().unwrap().into(),
        url: committed["url"].as_str().unwrap().into(),
    };
    assert!(
        execute(
            &mut browser,
            false,
            std::slice::from_ref(child),
            "++globalThis.seen"
        )
        .is_err()
    );
    assert_eq!(execute(&mut browser,false,std::slice::from_ref(&replacement),
        "new Promise(resolve => setTimeout(() => resolve([typeof globalThis.seen,location.href]), 1))")
        .unwrap()[0]["result"],serde_json::json!(["undefined",replacement.url]));
    browser
        .evaluate_script("document.getElementById('own').remove()")
        .unwrap();
    browser.advance_time(16).unwrap();
    assert!(
        execute(
            &mut browser,
            false,
            &[frames[0].clone(), replacement],
            "++globalThis.seen"
        )
        .is_err()
    );
    assert_eq!(
        execute(&mut browser, false, &frames[..1], "globalThis.seen").unwrap()[0]["result"],
        4
    );
}
