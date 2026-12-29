use ceri_engine::{
    AppUrl, Browser, NavigationError, Resource, ResourceProvider, ResourceRequest, ResourceResponse,
};
use std::collections::BTreeMap;
use std::rc::Rc;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

#[derive(Clone, Default)]
struct Site {
    headers: BTreeMap<String, String>,
    document: &'static str,
    requests: Arc<Mutex<Vec<(String, bool)>>>,
}

impl Site {
    fn new(coop: &str, coep: &str, permissions: &str) -> Self {
        let headers = [
            ("cross-origin-opener-policy", coop),
            ("cross-origin-embedder-policy", coep),
            ("permissions-policy", permissions),
        ]
        .into_iter()
        .filter(|(_, value)| !value.is_empty())
        .map(|(key, value)| (key.to_string(), value.to_string()))
        .collect();
        Self {
            headers,
            document: "<body><iframe></iframe>",
            ..Self::default()
        }
    }

    fn browser(&self) -> Browser {
        Browser::with_resource_provider(Default::default(), Rc::new(self.clone()))
            .with_web_mode(true)
            .with_site_domain(|host| {
                if host.ends_with(".example.test") {
                    "example.test"
                } else {
                    host
                }
            })
    }
}

impl ResourceProvider for Site {
    fn provide(&self, _: &AppUrl) -> Result<Option<Resource>, NavigationError> {
        Ok(None)
    }

    fn provide_response(
        &self,
        request: &ResourceRequest,
    ) -> Result<Option<ResourceResponse>, NavigationError> {
        let url = request.url();
        self.requests
            .lock()
            .unwrap()
            .push((url.to_string(), request.sends_credentials()));
        let mut headers = BTreeMap::new();
        let (mime, body) = match url.path() {
            "/" => {
                headers = self.headers.clone();
                ("text/html", self.document)
            }
            "/controlled" => {
                let policy = url.query().trim_start_matches('?');
                headers.insert("cross-origin-embedder-policy".into(), policy.to_string());
                let referred = request.headers().get("referer").map(String::as_str);
                assert_eq!(referred, Some("https://app.example.test/"));
                (
                    "text/javascript",
                    r#"
                    fetch('https://peer.example.test/background', {mode:'no-cors',credentials:'include'})
                        .then(() => postMessage('loaded'), () => postMessage('refused'))
                "#,
                )
            }
            "/frame" | "/worker" => {
                if url.query().contains("isolated") {
                    headers.insert("cross-origin-embedder-policy".into(), "require-corp".into());
                }
                if url.query().contains("public") {
                    headers.insert("cross-origin-resource-policy".into(), "cross-origin".into());
                }
                if url.path() == "/frame" {
                    (
                        "text/html",
                        r#"<script>parent.postMessage([location.search,crossOriginIsolated,typeof SharedArrayBuffer].join(), '*')</script>"#,
                    )
                } else {
                    (
                        "text/javascript",
                        "postMessage([crossOriginIsolated,typeof SharedArrayBuffer].join())",
                    )
                }
            }
            "/message" => {
                headers.insert("cross-origin-embedder-policy".into(), "require-corp".into());
                headers.insert("cross-origin-resource-policy".into(), "cross-origin".into());
                (
                    "text/html",
                    r#"<script>
                    onmessage=e=>parent.postMessage([crossOriginIsolated,e.type,e.data.byteLength].join(),"*");
                    onmessageerror=e=>parent.postMessage([crossOriginIsolated,e.type].join(),"*");
                    parent.postMessage("ready","*")
                </script>"#,
                )
            }
            "/loop" | "/back" => {
                let next = if url.path() == "/loop" {
                    "https://peer.example.test/back"
                } else {
                    "https://app.example.test/received"
                };
                headers.insert("location".into(), next.into());
                return ResourceResponse::new(302, "text/plain", headers, Vec::new()).map(Some);
            }
            "/redirect" => {
                headers.insert("location".into(), "https://peer.example.test/final".into());
                return ResourceResponse::new(302, "text/plain", headers, Vec::new()).map(Some);
            }
            path => {
                if let Some(policy) = path.strip_prefix("/corp/") {
                    headers.insert("cross-origin-resource-policy".into(), policy.to_string());
                }
                if path == "/cors" {
                    headers.insert(
                        "access-control-allow-origin".into(),
                        "https://app.example.test".into(),
                    );
                    headers.insert("access-control-allow-credentials".into(), "true".into());
                    headers.insert("cross-origin-resource-policy".into(), "same-origin".into());
                }
                (
                    "text/javascript",
                    "window.hits.push(document.currentScript.src)",
                )
            }
        };
        ResourceResponse::new(200, mime, headers, body.as_bytes()).map(Some)
    }
}

fn wait_for(browser: &mut Browser, condition: &str) {
    let deadline = Instant::now() + Duration::from_secs(8);
    while browser.evaluate_script(condition).unwrap() != "true" {
        assert!(
            Instant::now() < deadline,
            "{condition} {:?}",
            browser.console_logs()
        );
        browser.pump().unwrap();
        browser.advance_time(16).unwrap();
        std::thread::sleep(Duration::from_millis(1));
    }
}

#[test]
fn isolation_needs_a_trusted_origin_both_policies_and_permission() {
    for (coop, coep, permissions, isolated) in [
        ("", "", "", false),
        ("same-origin", "", "", false),
        ("", "require-corp", "", false),
        ("same-origin-allow-popups", "require-corp", "", false),
        ("same-origin", "require-corp", "", true),
        ("same-origin", "credentialless", "", true),
        ("same-origin", "require-corp; report-to=\"group\"", "", true),
        ("same-origin", "require-corp, credentialless", "", false),
        ("same-origin, same-origin", "require-corp", "", false),
        (
            "same-origin",
            "require-corp",
            "cross-origin-isolated=()",
            false,
        ),
        (
            "same-origin",
            "require-corp",
            "camera=(), cross-origin-isolated=(self)",
            true,
        ),
    ] {
        let mut browser = Site::new(coop, coep, permissions).browser();
        for url in [
            "https://app.example.test/",
            "http://app.example.test/",
            "http://dev.localhost/",
        ] {
            browser.navigate(url).unwrap();
            let active = isolated && url != "http://app.example.test/";
            assert_eq!(
                browser
                    .evaluate_script(
                        r#"(() => {
                const f = document.querySelector('iframe').contentWindow;
                return [crossOriginIsolated, typeof SharedArrayBuffer,
                    f.crossOriginIsolated, typeof f.SharedArrayBuffer].join();
            })()"#
                    )
                    .unwrap(),
                if active {
                    "true,function,true,function"
                } else {
                    "false,undefined,false,undefined"
                },
                "{url} {coop} {coep} {permissions}"
            );
        }
    }
}

#[test]
fn the_inspector_reports_the_current_documents_security_and_shared_memory_access() {
    for (url, permission, security, isolation, features) in [
        ("https://app.example.test/", "", "Secure", "Isolated", 2),
        (
            "https://app.example.test/",
            "cross-origin-isolated=()",
            "Secure",
            "NotIsolatedFeatureDisabled",
            1,
        ),
        (
            "http://app.example.test/",
            "",
            "InsecureScheme",
            "NotIsolated",
            0,
        ),
        (
            "http://dev.localhost/",
            "",
            "SecureLocalhost",
            "Isolated",
            2,
        ),
    ] {
        let mut browser = Site::new("same-origin", "require-corp", permission).browser();
        let (tx, rx) = std::sync::mpsc::channel();
        browser.attach_inspector(1, tx);
        browser.navigate(url).unwrap();
        browser.inspect(1, r#"{"id":1,"method":"Page.getFrameTree"}"#);
        let reply = rx
            .try_iter()
            .map(|message| serde_json::from_str::<serde_json::Value>(&message).unwrap())
            .find(|response| response["id"] == 1)
            .unwrap();
        let frame = &reply["result"]["frameTree"]["frame"];
        assert_eq!(frame["secureContextType"], security, "{frame}");
        assert_eq!(
            frame["crossOriginIsolatedContextType"], isolation,
            "{frame}"
        );
        assert_eq!(
            frame["gatedAPIFeatures"].as_array().unwrap().len(),
            features
        );
    }
}

#[test]
fn workers_and_frames_need_compatible_responses_and_delegation() {
    for embedder in ["require-corp", "credentialless"] {
        let mut site = Site::new("same-origin", embedder, "");
        site.document = r#"<body>
            <script>
                window.results = [];
                onmessage = e => results.push(e.data);
                const run = (name, url) => {
                    const worker = new Worker(url);
                    worker.onmessage = e => results.push(name + ':' + e.data);
                    worker.onerror = () => results.push(name + ':error');
                };
                run('file', '/worker?isolated');
                run('other', '/worker');
                run('blob', URL.createObjectURL(new Blob(['postMessage([crossOriginIsolated, typeof SharedArrayBuffer].join())'],{type:'text/javascript'})));
            </script>
            <iframe src="/frame?unprotected"></iframe>
            <iframe src="/frame?isolated"></iframe>
            <iframe src="/frame?isolated-limited" allow="cross-origin-isolated 'none'"></iframe>
            <iframe src="https://peer.example.test/frame?isolated"></iframe>
            <iframe src="https://peer.example.test/frame?isolated-public-normal"></iframe>
            <iframe src="https://peer.example.test/frame?isolated-public-allowed" allow="cross-origin-isolated *"></iframe>"#;
        let mut browser = site.browser();
        browser.navigate("https://app.example.test/").unwrap();
        wait_for(&mut browser, "results.length >= 7");
        for _ in 0..10 {
            browser.advance_time(16).unwrap();
        }
        assert_eq!(
            browser.evaluate_script("results.sort().join('|')").unwrap(),
            "?isolated,true,function|?isolated-limited,false,undefined|?isolated-public-allowed,true,function|?isolated-public-normal,false,undefined|blob:true,function|file:true,function|other:error",
            "{embedder} {:?}",
            browser.console_logs()
        );
    }
}

#[test]
fn no_cors_responses_obey_resource_policy_and_credentialless_redirects() {
    for embedder in ["", "require-corp", "credentialless"] {
        let mut site = Site::new("same-origin", embedder, "");
        site.document = r#"<script>
            window.results = [];
            const peer = 'https://peer.example.test';
            const check = (n,path,mode='no-cors') =>
                fetch(path,{mode,credentials:'include'}).then(
                    () => results.push(n+'-ok'),
                    () => results.push(n+'-blocked'));
            check(1,peer+'/corp/same-origin');
            check(2,peer+'/corp/same-site');
            check(3,'https://different.test/corp/same-site');
            check(4,peer+'/corp/cross-origin');
            check(5,peer+'/ordinary');
            check(6,peer+'/cors','cors');
            check(7,'/redirect');
            check(8,'/corp/same-origin');
        </script>"#;
        let mut browser = site.browser();
        browser.navigate("https://app.example.test/").unwrap();
        wait_for(&mut browser, "results.length == 8");
        let unspecified = if embedder == "require-corp" {
            "blocked"
        } else {
            "ok"
        };
        assert_eq!(
            browser.evaluate_script("results.sort().join()").unwrap(),
            format!("1-blocked,2-ok,3-blocked,4-ok,5-{unspecified},6-ok,7-{unspecified},8-ok"),
            "{embedder} {:?}",
            browser.console_logs()
        );
        let requests = site.requests.lock().unwrap();
        for (url, credentials) in requests.iter() {
            let send = embedder != "credentialless"
                || url.starts_with("https://app.example.test/")
                || url.ends_with("/cors");
            assert_eq!(*credentials, send, "{embedder} {url}");
        }
        assert!(requests.iter().any(|(url, _)| url.ends_with("/final")));
    }
}

#[test]
fn isolated_workers_receive_shared_wasm_memory_and_report_changes() {
    let mut site = Site::new("same-origin", "require-corp", "");
    site.document = r#"<script>
        const memory = new WebAssembly.Memory({initial:1, maximum:1, shared:true});
        const worker = new Worker(URL.createObjectURL(new Blob([
            "onmessage=e=>{const values=new Int32Array(e.data.m.buffer);Atomics.add(values,0,1);postMessage(e.data.a)}"
        ],{type:'text/javascript'})));
        const words = new Int32Array(memory.buffer);
        words[0] = 41;
        worker.onmessage = e => window.answer = [e.data[0], words[0]].join();
        worker.postMessage({m:memory, a:words});
    </script>"#;
    let mut browser = site.browser();
    browser.navigate("https://app.example.test/").unwrap();
    wait_for(&mut browser, "typeof window.answer === 'string'");
    assert_eq!(browser.evaluate_script("answer").unwrap(), "42,42");
}

#[test]
fn shared_memory_only_reaches_same_origin_isolated_frames() {
    for (url, allow, result) in [
        ("/message", "", "true,message,8"),
        (
            "/message",
            "cross-origin-isolated 'none'",
            "DataCloneError,4",
        ),
        (
            "https://peer.example.test/message",
            "cross-origin-isolated",
            "true,messageerror",
        ),
        (
            "https://peer.example.test/message",
            "",
            "false,messageerror",
        ),
    ] {
        let mut site = Site::new("same-origin", "require-corp", "");
        site.document = r#"<body><script>
            window.result = "";
            onmessage = e => {
                if (e.data !== 'ready') { result = e.data; return }
                const local = new ArrayBuffer(4);
                try { e.source.postMessage(new SharedArrayBuffer(8),'*',[local]) }
                catch (error) { result = [error.name, local.byteLength].join() }
            }
        </script>"#;
        let mut browser = site.browser();
        browser.navigate("https://app.example.test/").unwrap();
        browser
            .evaluate_script(&format!(
                r#"
            const f = document.createElement('iframe');
            f.allow = "{allow}";
            f.src = "{url}";
            document.body.append(f)
        "#
            ))
            .unwrap();
        wait_for(&mut browser, "result !== ''");
        assert_eq!(
            browser.evaluate_script("result").unwrap(),
            result,
            "{url} {allow}"
        );
    }
}

#[test]
fn isolation_headers_follow_structured_field_boundaries() {
    for (suffix, permission, expected) in [
        (";flag=?2", "", false),
        (r#";report-to="bad\q""#, "", false),
        (";delay=1.2345", "", false),
        (";flag=?1;delay=1.234", "", true),
        (r#";report-to="ok,\"test""#, "", true),
        ("", "self", true),
        ("", "(self);report-to=group", true),
        ("", "(*)", true),
        ("", r#"("https://*.example.test")"#, true),
        ("", r#"("https://*.other.test")"#, false),
        ("", r#"(), camera=("a,cross-origin-isolated=*")"#, false),
        ("", "(), cross-origin-isolated=(self)", true),
        ("", "(self), cross-origin-isolated=()", false),
    ] {
        let policy = format!("cross-origin-isolated={permission}");
        let mut browser = Site::new(
            "same-origin",
            &format!("require-corp{suffix}"),
            if permission.is_empty() { "" } else { &policy },
        )
        .browser();
        browser.navigate("https://app.example.test/").unwrap();
        assert_eq!(
            browser.evaluate_script("crossOriginIsolated").unwrap(),
            expected.to_string(),
            "{suffix} {permission}"
        );
    }
}

#[test]
fn a_redirect_back_to_the_page_does_not_restore_omitted_credentials() {
    let mut site = Site::new("same-origin", "credentialless", "");
    site.document = r#"<script>window.hits=[]</script>
        <script src="/loop"></script>
        <script src="/own"></script>"#;
    let mut browser = site.browser();
    browser.navigate("https://app.example.test/").unwrap();
    wait_for(&mut browser, "hits.length == 2");
    let requests = site.requests.lock().unwrap();
    for (path, sent) in [
        ("/loop", true),
        ("/back", false),
        ("/received", false),
        ("/own", true),
    ] {
        assert!(
            requests
                .iter()
                .any(|(url, credentials)| url.ends_with(path) && *credentials == sent),
            "{path} {requests:?}"
        );
    }
}

#[test]
fn the_worker_entry_uses_its_creator_then_follows_its_own_policy() {
    for (creator, script, result, credentials) in [
        ("credentialless", "require-corp", "refused", true),
        ("require-corp", "credentialless", "loaded", false),
    ] {
        let site = Site::new("same-origin", creator, "");
        let mut browser = site.browser();
        browser.navigate("https://app.example.test/").unwrap();
        browser
            .evaluate_script(&format!(
                r#"
            window.reply = 'waiting';
            const worker = new Worker('/controlled?{script}');
            worker.onmessage = e => reply = e.data;
            worker.onerror = () => reply = 'failed';
        "#
            ))
            .unwrap();
        wait_for(&mut browser, "reply !== 'waiting'");
        assert_eq!(browser.evaluate_script("reply").unwrap(), result);
        assert!(
            site.requests
                .lock()
                .unwrap()
                .iter()
                .any(|(url, send)| url.ends_with("/background") && *send == credentials)
        );
    }
}
