use ceri_engine::{
    AppUrl, Browser, CommandCall, CommandError, CommandReply, CommandRouter, ExtensionWorker,
    NavigationError, Resource, ResourceProvider, ResourceRequest, ResourceResponse,
    fetch_for_extension, fetch_for_extension_with_files,
};
use serde_json::{Value, json};
use std::cell::{Cell, RefCell};
use std::rc::Rc;

const ID: &str = "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa";
const ORIGIN: &str = "chrome-extension://aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa";

#[derive(Default)]
struct Network {
    requests: RefCell<Vec<ResourceRequest>>,
    messages: RefCell<Vec<Value>>,
    cancelled: RefCell<Vec<u32>>,
}

impl ResourceProvider for Network {
    fn provide(&self, _: &AppUrl) -> Result<Option<Resource>, NavigationError> {
        unreachable!()
    }

    fn provide_response(
        &self,
        request: &ResourceRequest,
    ) -> Result<Option<ResourceResponse>, NavigationError> {
        self.requests.borrow_mut().push(request.clone());
        let mut headers = std::collections::BTreeMap::from([
            ("set-cookie".into(), "secret=1".into()),
            ("x-data".into(), "hidden".into()),
            ("content-type".into(), "application/json".into()),
        ]);
        let status = match request.url().path() {
            "/preflight" if request.method() == "OPTIONS" => {
                headers.insert("access-control-allow-origin".into(), "*".into());
                headers.insert("access-control-allow-methods".into(), "PUT".into());
                200
            }
            "/go" => {
                headers.insert("location".into(), "https://other.example/data".into());
                302
            }
            "/public" => {
                headers.insert("access-control-allow-origin".into(), "*".into());
                200
            }
            _ => 201,
        };
        ResourceResponse::new(
            status,
            "application/json",
            headers,
            br#"{"ok":true}"#.to_vec(),
        )
        .map(Some)
    }
}

impl CommandRouter for Network {
    fn invoke(&self, call: CommandCall, reply: CommandReply) {
        assert_eq!(call.window, ID);
        assert_eq!(call.origin, ORIGIN);
        assert_eq!(call.command, "network.fetch");
        let files = [("data/a b.json".to_string(), br#"{"a":3}"#.to_vec())].into();
        let answer = fetch_for_extension_with_files(ID, None, &call.payload, self, &files, |url| {
            Ok(url.host() == "allowed.example")
        });
        reply.send(answer.map_err(CommandError::failed));
    }

    fn event(&self, window: &str, name: &str, payload: &str) {
        assert_eq!(window, ID);
        match name {
            "response" => self
                .messages
                .borrow_mut()
                .push(serde_json::from_str(payload).unwrap()),
            "network.abort" => self
                .cancelled
                .borrow_mut()
                .push(serde_json::from_str(payload).unwrap()),
            _ => panic!("{name}"),
        }
    }
}

fn run(source: &str) -> (Rc<Network>, Value) {
    let host = Rc::new(Network::default());
    let mut worker = ExtensionWorker::new(
        ID,
        &json!({"manifest_version": 3}),
        "worker.js",
        false,
        [(
            "worker.js".into(),
            format!("chrome.runtime.onMessage.addListener(async () => {{ {source} }});"),
        )]
        .into(),
        host.clone(),
    )
    .unwrap();
    worker
        .dispatch("message", r#"{"id":1,"sender":{},"message":"test"}"#)
        .unwrap();
    for _ in 0..10 {
        worker.pump().unwrap();
        if !host.messages.borrow().is_empty() {
            break;
        }
    }
    let message = host.messages.borrow_mut().pop().expect("worker answer");
    assert_eq!(message["error"], Value::Null, "{message}");
    (host, message["value"].clone())
}

#[test]
fn workers_fetch_approved_package_files_without_contacting_the_network() {
    let (host, result) = run(r#"
        const url=chrome.runtime.getURL("data/a%20b.json") + "?v=1#item";
        const r = await fetch(url,{mode:"same-origin"});
        const range=await fetch("/data/a%20b.json",{headers:{Range:"bytes=1-3"}});
        const head=await fetch("/data/a%20b.json",{method:"HEAD"});
        const missing=await fetch("missing.txt").then(()=>false,()=>true);
        const foreign=await fetch("chrome-extension://bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb/data/a%20b.json").then(()=>false,()=>true);
        return [r.url,r.type,r.status,r.statusText,r.headers.get("content-type"),await r.json(),await range.text(),await head.text(),missing,foreign];
    "#);
    assert_eq!(
        result,
        json!([format!("{ORIGIN}/data/a%20b.json?v=1"),"basic",200,"OK","application/json",{"a":3},r#""a""#,r#"{"a":3}"#,true,true])
    );
    assert!(host.requests.borrow().is_empty());
}

#[test]
fn package_reads_check_identity_and_policy_before_returning_file_bytes() {
    let provider = Network::default();
    let files = [("data.txt".to_string(), b"text".to_vec())].into();
    let request = |target: &str, policy| {
        let packet = json!({"url":target,"method":"GET","body":"","headers":{}});
        fetch_for_extension_with_files(ID, policy, &packet.to_string(), &provider, &files, |_| {
            panic!("web permission on a packaged request")
        })
    };
    let own = format!("{ORIGIN}/data.txt");
    assert!(request(&own, Some("connect-src 'self'")).is_ok());
    assert!(request(&own, Some("connect-src 'none'")).is_err());
    assert!(
        request(
            "chrome-extension://bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb/data.txt",
            None
        )
        .is_err()
    );
    assert!(request("data.txt", None).is_err());
    assert!(provider.requests.borrow().is_empty());
}

#[test]
fn worker_fetch_uses_native_requests_responses_and_filters_forbidden_headers() {
    let (host, answer) = run(r#"
        const request = new Request("https://allowed.example/path", {
            method: "POST",
            headers: {authorization: "Bearer example", origin: "https://fake.example",
                "x-http-method-override": "GET, TRACE", cookie: "secret=0", "sec-foo": "one",
                "content-type": "application/json"},
            body: JSON.stringify({user:"reading"})
        });
        const r = await fetch(request);
        const copy = r.clone();
        const json = await copy.json();
        return [r.type, r.status, r.ok, json.ok, r.headers.get("set-cookie"), r.headers.get("x-data"),
            request.bodyUsed, r.bodyUsed, copy.bodyUsed, r.url, await r.text()];
    "#);
    assert_eq!(
        answer,
        json!([
            "basic",
            201,
            true,
            true,
            null,
            "hidden",
            true,
            false,
            true,
            "https://allowed.example/path",
            r#"{"ok":true}"#
        ])
    );
    let reqs = host.requests.borrow();
    assert_eq!(reqs.len(), 1);
    let req = &reqs[0];
    assert_eq!(req.method(), "POST");
    assert_eq!(req.body(), br#"{"user":"reading"}"#);
    assert_eq!(req.headers()["origin"], ORIGIN);
    assert_eq!(req.headers()["authorization"], "Bearer example");
    assert!(req.sends_credentials());
    for name in ["cookie", "sec-foo", "x-http-method-override"] {
        assert!(!req.headers().contains_key(name));
    }
}

#[test]
fn cors_filters_ungranted_responses_in_the_host_and_checks_every_redirect() {
    let (host, answer) = run(r#"
        const start = "https://allowed.example/go";
        const foreign = "https://other.example/";
        async function test(url, init) {
            try {
                const r = await fetch(url, init);
                return [r.type, r.status, r.headers.get("x-data"), await r.text()];
            } catch (e) { return e.name; }
        }
        return await Promise.all([
            test(start, {headers:{authorization:"Bearer example"}}),
            test(start, {redirect:"manual"}),
            test(start, {redirect:"error"}),
            test(foreign+"public"),
            test(foreign+"private", {mode:"no-cors"}),
            test(foreign+"private", {mode:"same-origin"}),
            test(foreign+"private", {method:"PUT"}),
            test(foreign+"public", {credentials:"include"})
        ]);
    "#);
    assert_eq!(
        answer,
        json!([
            "TypeError",
            ["opaqueredirect", 0, null, ""],
            "TypeError",
            ["cors", 200, null, r#"{"ok":true}"#],
            ["opaque", 0, null, ""],
            "TypeError",
            "TypeError",
            "TypeError"
        ])
    );
    let reqs = host.requests.borrow();
    assert_eq!(reqs.len(), 8);
    assert_eq!(reqs[1].headers()["origin"], "null");
    assert!(!reqs[1].headers().contains_key("authorization"));
    assert!(!reqs[1].sends_credentials());
    assert_eq!(reqs[4].headers()["origin"], ORIGIN);
    assert_eq!(reqs[6].method(), "OPTIONS");
    assert_eq!(reqs[7].framing(), &[ORIGIN]);
    assert!(reqs[7].sends_credentials());
}

#[test]
fn abort_signals_discard_pending_answers_and_prevent_pre_aborted_requests() {
    let (host, answer) = run(r#"
        const controller = new AbortController();
        const init = {signal: controller.signal};
        const url = "https://allowed.example/data";
        const first = fetch(url, init).catch(e => e);
        controller.abort("stopped");
        return await Promise.all([first, fetch(url, init).catch(e => e)]);
    "#);
    assert_eq!(answer, json!(["stopped", "stopped"]));
    assert_eq!(host.requests.borrow().len(), 1);
    assert_eq!(host.cancelled.borrow().len(), 1);
}

#[test]
fn browser_revalidates_inputs_policy_and_revocation_independently_of_the_child() {
    let provider = Network::default();
    let mut args =
        json!({"method":"GET","url":"https://allowed.example/go","headers":{},"body":""});
    let policy = Some("connect-src https://allowed.example");
    let send =
        |args: &Value| fetch_for_extension(ID, policy, &args.to_string(), &provider, |_| Ok(true));
    assert!(send(&args).is_err());
    assert_eq!(provider.requests.borrow().len(), 1);
    for method in ["CONNECT", "TRACE", "TRACK", "INVALID REQUEST"] {
        args["method"] = json!(method);
        assert!(send(&args).is_err());
    }
    args["method"] = json!("GET");
    for url in [
        "file:///tmp/test",
        "chrome-extension://host/path",
        "data:text/plain,test",
        "https://other.example/",
    ] {
        args["url"] = json!(url);
        assert!(send(&args).is_err());
    }
    assert_eq!(provider.requests.borrow().len(), 1);
    args["url"] = json!("https://allowed.example/data");
    let current = Cell::new(true);
    assert!(
        fetch_for_extension(ID, None, &args.to_string(), &provider, |_| Ok(
            current.replace(false)
        ))
        .is_err()
    );
    assert_eq!(provider.requests.borrow().len(), 2);
}

#[test]
fn popup_fetch_preserves_package_navigation_boundaries() {
    let network = Rc::new(Network::default());
    let mut browser = Browser::extension_page(
        ID,
        json!({"manifest_version":3}),
        "popup.html",
        [
            (
                "popup.html".into(),
                br#"<body><script src="panel.js"></script>"#.to_vec(),
            ),
            (
                "panel.js".into(),
                br#"fetch("https://allowed.example/news",{credentials:"omit"})
                .then(r => r.json()).then(data => document.body.textContent=String(data.ok));"#
                    .to_vec(),
            ),
        ]
        .into(),
        network.clone(),
    )
    .unwrap();
    browser.navigate(&format!("{ORIGIN}/popup.html")).unwrap();
    browser.pump().unwrap();
    assert_eq!(
        browser
            .evaluate_script("document.body.textContent")
            .unwrap(),
        "true"
    );
    assert_eq!(network.requests.borrow().len(), 1);
    assert!(!network.requests.borrow()[0].sends_credentials());
    assert!(browser.navigate("https://allowed.example/news").is_err());
}

#[test]
fn cancellation_during_preflight_prevents_sending_the_body() {
    let provider = Network::default();
    let request = json!({
        "method": "PUT", "url": "https://other.example/preflight",
        "headers": {}, "body": "YQ=="
    });
    let send = |cancel| {
        fetch_for_extension(ID, None, &request.to_string(), &provider, |_| {
            if cancel && !provider.requests.borrow().is_empty() {
                Err("Cancelled".into())
            } else {
                Ok(false)
            }
        })
    };
    let methods = || {
        provider
            .requests
            .borrow()
            .iter()
            .map(|r| r.method().to_string())
            .collect::<Vec<_>>()
    };
    assert!(send(true).is_err());
    assert_eq!(methods(), ["OPTIONS"]);
    provider.requests.borrow_mut().clear();
    assert!(send(false).is_err());
    assert_eq!(methods(), ["OPTIONS", "PUT"]);
}

#[test]
fn a_content_security_policy_can_deny_an_otherwise_granted_site() {
    let network = Rc::new(Network::default());
    let mut browser = Browser::extension_page(
        ID, json!({"manifest_version":3, "content_security_policy":{"extension_pages":"connect-src 'self'"}}), "popup.html",
        [
            ("popup.html".into(), br#"<body><script src="panel.js"></script>"#.to_vec()),
            ("panel.js".into(), br#"fetch("https://allowed.example/news").catch(() => document.body.textContent='blocked');"#.to_vec()),
        ].into(),
        network.clone(),
    ).unwrap();
    browser.navigate(&format!("{ORIGIN}/popup.html")).unwrap();
    browser.pump().unwrap();
    assert_eq!(
        browser
            .evaluate_script("document.body.textContent")
            .unwrap(),
        "blocked"
    );
    assert!(network.requests.borrow().is_empty());
}
