// what a site may learn of another and what its policies hold, each as a site would try it, with
// the honest use next to it

use super::{
    AppUrl, Browser, NavigationError, Resource, ResourceBundle, ResourceProvider, ResourceRequest,
    ResourceResponse,
};
use crate::host::{EngineHost, InputEvent};
use crate::layout::Size;
use std::collections::BTreeMap;
use std::rc::Rc;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

const VIEW: Size = Size {
    width: 300.0,
    height: 200.0,
};

#[derive(Clone)]
struct Answer {
    status: u16,
    mime: &'static str,
    headers: Vec<(&'static str, String)>,
    body: Vec<u8>,
}

impl Answer {
    fn new(mime: &'static str, body: impl Into<Vec<u8>>) -> Self {
        Self {
            status: 200,
            mime,
            headers: Vec::new(),
            body: body.into(),
        }
    }

    fn page(body: &str) -> Self {
        Self::new("text/html", body)
    }

    fn picture() -> Self {
        Self::new(
            "image/png",
            crate::png::encode_png(2, 2, 4, &[255, 0, 0, 255].repeat(4)),
        )
    }

    fn to(address: &str) -> Self {
        let mut answer = Self::new("text/plain", "");
        answer.status = 302;
        answer.with("location", address)
    }

    fn with(mut self, name: &'static str, value: &str) -> Self {
        self.headers.push((name, value.to_string()));
        self
    }
}

#[derive(Clone, Default)]
struct Web {
    answers: Arc<BTreeMap<String, Answer>>,
    asked: Arc<Mutex<Vec<String>>>,
}

impl ResourceProvider for Web {
    fn provide(&self, _: &AppUrl) -> Result<Option<Resource>, NavigationError> {
        Ok(None)
    }

    fn shared(&self) -> Option<Arc<dyn ResourceProvider + Send + Sync>> {
        Some(Arc::new(self.clone()))
    }

    fn provide_response(
        &self,
        request: &ResourceRequest,
    ) -> Result<Option<ResourceResponse>, NavigationError> {
        let url = request.url().without_fragment().to_string();
        self.asked.lock().unwrap().push(url.clone());
        let Some(answer) = self.answers.get(&url) else {
            return Ok(None);
        };
        let headers = (answer.headers.iter())
            .map(|(name, value)| (name.to_string(), value.clone()))
            .collect();
        ResourceResponse::new(answer.status, answer.mime, headers, answer.body.clone()).map(Some)
    }
}

struct Visit {
    host: EngineHost,
    web: Web,
}

impl Visit {
    fn new(answers: &[(&str, Answer)]) -> Self {
        let web = Web {
            answers: Arc::new(
                (answers.iter())
                    .map(|(url, answer)| (url.to_string(), answer.clone()))
                    .collect(),
            ),
            asked: Arc::default(),
        };
        let browser =
            Browser::with_resource_provider(ResourceBundle::default(), Rc::new(web.clone()))
                .with_web_mode(true);
        let mut host = EngineHost::new(browser, VIEW);
        host.navigate("https://page.test/").expect("the page");
        let mut visit = Self { host, web };
        visit.turns(12);
        visit
    }

    fn turns(&mut self, count: usize) {
        for _ in 0..count {
            self.host.browser_mut().pump().expect("a pump");
            (self.host.input(InputEvent::AdvanceTime(5))).expect("time");
            std::thread::sleep(Duration::from_millis(1));
        }
    }

    // whether it holds after some turns, and after as many more as threads of a busy computer
    // need where it should
    fn ends_up(&mut self, should: bool, holds: impl Fn(&mut Self) -> bool) -> bool {
        self.turns(12);
        let started = Instant::now();
        while should && !holds(self) && started.elapsed() < Duration::from_secs(20) {
            self.turns(1);
        }
        holds(self)
    }

    fn read(&mut self, source: &str) -> String {
        self.host.evaluate(source).expect("a script")
    }

    // what the page writes to its log once it has written this many lines, sorted
    fn log(&mut self, lines: usize) -> Vec<String> {
        let started = Instant::now();
        while self.read("log.length").parse::<usize>().unwrap() < lines {
            assert!(
                started.elapsed() < Duration::from_secs(20),
                "{}",
                self.read("log.join(' | ')")
            );
            self.turns(1);
        }
        self.turns(3);
        let mut log: Vec<_> = (self.read("log.join('\\n')").lines())
            .map(str::to_string)
            .collect();
        log.sort();
        log
    }

    fn asked_for(&self, url: &str) -> bool {
        self.web
            .asked
            .lock()
            .unwrap()
            .iter()
            .any(|asked| asked == url)
    }
}

#[test]
fn a_canvas_keeps_the_pixels_of_a_picture_that_came_by_way_of_another_site() {
    let page = r#"<script>
        const log = [];
        const show = (name, src, cors) => {
            const image = new Image();
            if (cors !== undefined) image.crossOrigin = cors;
            image.onerror = () => log.push(name + " error");
            image.onload = () => {
                const context = document.createElement("canvas").getContext("2d");
                context.drawImage(image, 0, 0);
                try { log.push(name + " " + context.getImageData(0, 0, 1, 1).data.join()); }
                catch (e) { log.push(name + " " + e.name); }
            };
            image.src = src;
        };
        show("own", "/own.png");
        show("moved", "/moved.png");
        show("away", "/away.png");
        show("round", "/round.png");
        show("other", "https://other.test/plain.png");
        show("asked", "https://other.test/open.png", "anonymous");
        show("asked away", "/away-open.png", "");
        show("refused", "https://other.test/shut.png", "anonymous");
        show("refused away", "/away-shut.png", "anonymous");
    </script>"#;
    let open = Answer::picture().with("access-control-allow-origin", "https://page.test");
    let mut visit = Visit::new(&[
        ("https://page.test/", Answer::page(page)),
        ("https://page.test/own.png", Answer::picture()),
        ("https://page.test/moved.png", Answer::to("/own.png?1")),
        ("https://page.test/own.png?1", Answer::picture()),
        ("https://page.test/own.png?2", Answer::picture()),
        (
            "https://page.test/away.png",
            Answer::to("https://other.test/plain.png?1"),
        ),
        (
            "https://page.test/round.png",
            Answer::to("https://other.test/back"),
        ),
        (
            "https://page.test/away-open.png",
            Answer::to("https://other.test/open.png?1"),
        ),
        (
            "https://page.test/away-shut.png",
            Answer::to("https://other.test/shut.png?1"),
        ),
        (
            "https://other.test/back",
            Answer::to("https://page.test/own.png?2"),
        ),
        ("https://other.test/plain.png", Answer::picture()),
        ("https://other.test/plain.png?1", Answer::picture()),
        ("https://other.test/open.png", open.clone()),
        ("https://other.test/open.png?1", open),
        ("https://other.test/shut.png", Answer::picture()),
        ("https://other.test/shut.png?1", Answer::picture()),
    ]);
    assert_eq!(
        visit.log(9),
        [
            "asked 255,0,0,255",
            "asked away 255,0,0,255",
            "away SecurityError",
            "moved 255,0,0,255",
            "other SecurityError",
            "own 255,0,0,255",
            "refused away error",
            "refused error",
            "round SecurityError",
        ]
    );
}

#[test]
fn a_picture_shown_without_cors_does_not_open_when_it_is_asked_for_with_it() {
    let page = r#"<div style="width:9px;height:9px;background:url(https://other.test/a.png)"></div><script>
        const log = [];
        const plain = new Image();
        plain.onload = () => {
            log.push("plain");
            const asked = new Image();
            asked.crossOrigin = "anonymous";
            asked.onload = () => log.push("asked");
            asked.onerror = () => {
                const context = document.createElement("canvas").getContext("2d");
                context.drawImage(plain, 0, 0);
                try { context.getImageData(0, 0, 1, 1); log.push("read"); }
                catch (e) { log.push(e.name); }
            };
            asked.src = plain.src;
        };
        plain.src = "https://other.test/a.png";
    </script>"#;
    let mut visit = Visit::new(&[
        ("https://page.test/", Answer::page(page)),
        ("https://other.test/a.png", Answer::picture()),
    ]);
    assert_eq!(visit.log(2), ["SecurityError", "plain"]);
}

#[test]
fn a_page_measures_only_the_answers_it_may_read() {
    let page = r#"<script>const log = [];</script>
        <script src="/away.js"></script>
        <script src="/own.js"></script>
        <iframe src="https://other.test/frame"></iframe>
        <script>
        const entry = address => {
            const [it] = performance.getEntriesByName(new URL(address, location).href);
            return [it.decodedBodySize, it.responseStatus, it.contentType, it.transferSize > 0].join();
        };
        const show = (name, address, sent) =>
            sent.then(() => setTimeout(() => log.push(name + " " + entry(address)), 1));
        const get = (name, address, init) => show(name, address, fetch(address, init));
        const image = (name, address) => show(name, address, new Promise(done => {
            const it = new Image();
            it.onload = it.onerror = done;
            it.src = address;
        }));
        get("own", "/data");
        get("moved", "/moved");
        get("away", "/away", { mode: "no-cors", credentials: "include" });
        get("timed", "/away-timed", { mode: "no-cors" });
        get("half timed", "/away-half", { mode: "no-cors" });
        get("cors", "https://other.test/open");
        image("image", "https://other.test/secret?image");
        onload = () => {
            log.push("script " + entry("/away.js"));
            log.push("own script " + entry("/own.js"));
            log.push("frame " + entry("https://other.test/frame"));
        };
    </script>"#;
    let text = |body: &str| Answer::new("text/plain", body);
    let mut visit = Visit::new(&[
        ("https://page.test/", Answer::page(page)),
        ("https://page.test/data", text("own")),
        ("https://page.test/moved", Answer::to("/data?1")),
        ("https://page.test/data?1", text("moved")),
        (
            "https://page.test/own.js",
            Answer::new("text/javascript", "'own'"),
        ),
        (
            "https://page.test/away.js",
            Answer::to("https://other.test/away.js"),
        ),
        (
            "https://page.test/away",
            Answer::to("https://other.test/secret"),
        ),
        (
            "https://page.test/away-timed",
            Answer::to("https://other.test/timed"),
        ),
        (
            "https://page.test/away-half",
            Answer::to("https://other.test/half"),
        ),
        (
            "https://other.test/half",
            Answer::to("https://other.test/timed"),
        ),
        (
            "https://other.test/away.js",
            Answer::new("text/javascript", "'away'"),
        ),
        ("https://other.test/secret", text("secret")),
        ("https://other.test/secret?image", text("secret")),
        (
            "https://other.test/timed",
            text("timed").with("timing-allow-origin", "https://page.test"),
        ),
        (
            "https://other.test/open",
            text("open").with("access-control-allow-origin", "*"),
        ),
        ("https://other.test/frame", Answer::page("<p>frame</p>")),
    ]);
    assert_eq!(
        visit.log(10),
        [
            "away 0,0,,false",
            "cors 4,200,text/plain,false",
            "frame 0,0,,false",
            "half timed 0,0,,false",
            "image 0,0,,false",
            "moved 5,200,text/plain,true",
            "own 3,200,text/plain,true",
            "own script 5,200,text/javascript,true",
            "script 0,0,,false",
            "timed 5,0,,true",
        ]
    );
}

#[test]
fn a_digest_does_not_tell_what_is_in_an_answer_the_page_cannot_read() {
    let digest = |body: &str| format!("sha256-{}", crate::csp::digest(body.as_bytes(), 32));
    let page = format!(
        r#"<script>
        const log = [];
        const show = (name, address, init) => fetch(address, init)
            .then(r => log.push(name + " " + r.type), e => log.push(name + " " + e.name));
        const integrity = "{}", wrong = "{}";
        const mode = "no-cors";
        show("guessed", "https://other.test/me", {{ mode, integrity }});
        show("away", "/away", {{ mode, integrity }});
        show("wrong", "https://other.test/me", {{ mode, integrity: wrong }});
        show("bare", "https://other.test/me", {{ mode }});
        show("own", "/me", {{ mode, integrity }});
        show("cors", "https://other.test/open", {{ integrity }});
        show("manual", "/away", {{ redirect: "manual", integrity: "{}" }});
        </script>"#,
        digest("ada"),
        digest("ann"),
        digest(""),
    );
    let me = Answer::new("text/plain", "ada");
    let mut visit = Visit::new(&[
        ("https://page.test/", Answer::page(&page)),
        ("https://page.test/me", me.clone()),
        (
            "https://page.test/away",
            Answer::to("https://other.test/me"),
        ),
        ("https://other.test/me", me.clone()),
        (
            "https://other.test/open",
            me.with("access-control-allow-origin", "*"),
        ),
    ]);
    assert_eq!(
        visit.log(7),
        [
            "away TypeError",
            "bare opaque",
            "cors cors",
            "guessed TypeError",
            "manual TypeError",
            "own basic",
            "wrong TypeError",
        ]
    );
}

#[test]
fn rules_of_another_sites_sheet_are_closed_however_it_came() {
    let page = r#"
        <link id=own rel=stylesheet href="/own.css">
        <link id=moved rel=stylesheet href="/moved.css">
        <link id=away rel=stylesheet href="/away.css">
        <link id=other rel=stylesheet href="https://other.test/a.css">
        <link id=open rel=stylesheet crossorigin href="https://other.test/open.css">
        <link id=imports rel=stylesheet href="/imports.css">
        <p id=p class=secret>text</p>
        <script>
        const rules = id => {
            try { return [...document.getElementById(id).sheet.cssRules].map(r => r.cssText).join(); }
            catch (e) { return e.name; }
        };
        </script>"#;
    let css = |body: &str| Answer::new("text/css", body);
    let mut visit = Visit::new(&[
        ("https://page.test/", Answer::page(page)),
        ("https://page.test/own.css", css(".own { top: 1px }")),
        ("https://page.test/moved.css", Answer::to("/own.css")),
        (
            "https://page.test/away.css",
            Answer::to("https://other.test/a.css"),
        ),
        (
            "https://page.test/imports.css",
            css("@import url(https://other.test/theme.css); .mine { top: 2px }"),
        ),
        ("https://other.test/a.css", css(".a { top: 3px }")),
        ("https://other.test/theme.css", css(".secret { left: 4px }")),
        (
            "https://other.test/open.css",
            css(".open { top: 5px }").with("access-control-allow-origin", "*"),
        ),
    ]);
    for id in ["own", "moved"] {
        assert!(
            visit.read(&format!("rules('{id}')")).contains(".own"),
            "{id}"
        );
    }
    assert!(visit.read("rules('open')").contains(".open"));
    assert_eq!(visit.read("rules('away')"), "SecurityError");
    assert_eq!(visit.read("rules('other')"), "SecurityError");
    let imports = visit.read("rules('imports')");
    assert!(
        imports.contains("@import") && imports.contains(".mine"),
        "{imports}"
    );
    assert!(!imports.contains("secret"), "{imports}");
    // it styles the page all the same, also once a script has written to the sheet around it
    assert_eq!(visit.read("getComputedStyle(p).left"), "4px");
    visit.read("imports.sheet.insertRule('p { top: 6px }', 1); 0");
    assert_eq!(
        visit.read("[getComputedStyle(p).left, getComputedStyle(p).top].join()"),
        "4px,6px"
    );
    let asked = visit.web.asked.lock().unwrap().clone();
    let times = asked
        .iter()
        .filter(|url| url.ends_with("/theme.css"))
        .count();
    assert_eq!(times, 1);
}

#[test]
fn a_policy_holds_wherever_a_redirect_leads() {
    let page = r#"<script nonce=n>
        const log = [];
        const show = (name, sent) => sent.then(() => log.push(name + " came"), () => log.push(name + " refused"));
        const element = (tag, attribute, address) => new Promise((done, fail) => {
            const it = document.createElement(tag);
            it.onload = done;
            it.onerror = fail;
            if (tag === "link") it.rel = "stylesheet";
            it[attribute] = address;
            document.head.append(it);
        });
        show("fetch", fetch("https://cdn.test/go"));
        show("fetch inside", fetch("https://cdn.test/stay"));
        show("script", element("script", "src", "https://cdn.test/go.js"));
        show("script inside", element("script", "src", "https://cdn.test/lib/stay.js"));
        show("image", element("img", "src", "https://cdn.test/go.png"));
        show("image inside", element("img", "src", "https://cdn.test/stay.png"));
        show("sheet", element("link", "href", "https://cdn.test/go.css"));
        show("module", import("https://cdn.test/go.mjs"));
    </script>"#;
    let policy = "default-src 'none'; script-src 'nonce-n' https://cdn.test/lib/ https://cdn.test/go.js \
                  https://cdn.test/go.mjs; connect-src https://cdn.test; img-src https://cdn.test; \
                  style-src https://cdn.test";
    let open = |answer: Answer| answer.with("access-control-allow-origin", "*");
    let script = Answer::new("text/javascript", "0");
    let mut answers = vec![
        (
            "https://page.test/",
            Answer::page(page).with("content-security-policy", policy),
        ),
        (
            "https://cdn.test/go",
            open(Answer::to("https://evil.test/data")),
        ),
        (
            "https://cdn.test/stay",
            open(Answer::to("https://cdn.test/data")),
        ),
        (
            "https://cdn.test/data",
            open(Answer::new("text/plain", "data")),
        ),
        (
            "https://cdn.test/go.js",
            Answer::to("https://evil.test/x.js"),
        ),
        // a redirect may lead past the folder a policy names
        (
            "https://cdn.test/lib/stay.js",
            Answer::to("https://cdn.test/other/x.js"),
        ),
        ("https://cdn.test/other/x.js", script.clone()),
        (
            "https://cdn.test/go.png",
            Answer::to("https://evil.test/x.png"),
        ),
        (
            "https://cdn.test/stay.png",
            Answer::to("https://cdn.test/x.png"),
        ),
        ("https://cdn.test/x.png", Answer::picture()),
        (
            "https://cdn.test/go.css",
            Answer::to("https://evil.test/x.css"),
        ),
        (
            "https://cdn.test/go.mjs",
            open(Answer::to("https://evil.test/x.mjs")),
        ),
    ];
    let evil = [
        (
            "https://evil.test/data",
            open(Answer::new("text/plain", "data")),
        ),
        ("https://evil.test/x.js", script.clone()),
        ("https://evil.test/x.png", Answer::picture()),
        (
            "https://evil.test/x.css",
            Answer::new("text/css", "p { top: 0 }"),
        ),
        ("https://evil.test/x.mjs", open(script)),
    ];
    answers.extend(evil.iter().cloned());
    let mut visit = Visit::new(&answers);
    assert_eq!(
        visit.log(8),
        [
            "fetch inside came",
            "fetch refused",
            "image inside came",
            "image refused",
            "module refused",
            "script inside came",
            "script refused",
            "sheet refused",
        ]
    );
    // the request itself would have told the other site
    for (url, _) in evil {
        assert!(!visit.asked_for(url), "{url}");
    }
}

#[test]
fn a_page_served_as_sandboxed_has_nothing_of_its_site() {
    let page = "<title>as sent</title><form><input name=user><input type=password></form>\
                <a id=out href='/next' target=_blank>out</a>\
                <script>document.title = localStorage.length + ' ran'</script>";
    let visit = |policy: &str| {
        let answer = Answer::page(page).with("content-security-policy", policy);
        let mut visit = Visit::new(&[("https://page.test/", answer)]);
        let title = visit.read("document.title");
        (title, visit.host.browser().has_own_origin())
    };
    let shut = ("as sent".to_string(), false);
    assert_eq!(visit("sandbox"), shut);
    assert_eq!(visit("default-src *; sandbox allow-forms"), shut);
    // the origin is what a script would get at, so it does not run without
    assert_eq!(visit("sandbox allow-scripts"), shut);
    assert_eq!(
        visit("sandbox allow-same-origin"),
        ("as sent".to_string(), true)
    );
    let open = ("0 ran".to_string(), true);
    assert_eq!(visit("sandbox allow-scripts allow-same-origin"), open);
    assert_eq!(visit("img-src 'self'"), open);
    // the directive has no say from inside the page
    let inside = format!("<meta http-equiv=content-security-policy content=sandbox>{page}");
    let mut visit = Visit::new(&[("https://page.test/", Answer::page(&inside))]);
    assert_eq!(visit.read("document.title"), "0 ran");
}

#[test]
fn a_frame_served_as_sandboxed_is_shut_to_the_page_around_it() {
    let page = "<script>const heard = []; onmessage = e => heard.push(e.data)</script>\
                <iframe id=shut src=/upload></iframe><iframe id=part src=/part></iframe>";
    let inner = "<p>inner</p><script>parent.postMessage(origin, '*')</script>";
    let mut visit = Visit::new(&[
        ("https://page.test/", Answer::page(page)),
        (
            "https://page.test/upload",
            Answer::page(inner).with("content-security-policy", "sandbox"),
        ),
        ("https://page.test/part", Answer::page(inner)),
    ]);
    assert!(visit.ends_up(true, |visit| visit.read("heard.length") == "1"));
    assert_eq!(visit.read("shut.contentDocument === null"), "true");
    assert_eq!(
        visit.read("part.contentDocument.body.innerText.trim()"),
        "inner"
    );
    assert_eq!(visit.read("heard.join()"), "https://page.test");
}

#[test]
fn a_frame_hands_its_sandbox_on_to_the_frames_in_it() {
    let hears = |sandbox: &str, runs: bool| {
        let page = format!(
            "<script>const heard = []; onmessage = e => heard.push(e.data)</script>\
             <iframe {sandbox} src='https://other.test/'></iframe>"
        );
        let mut visit = Visit::new(&[
            ("https://page.test/", Answer::page(&page)),
            (
                "https://other.test/",
                Answer::page("<iframe src='https://third.test/'></iframe>"),
            ),
            (
                "https://third.test/",
                Answer::page("<script>top.postMessage('ran', '*')</script>"),
            ),
        ]);
        visit.ends_up(runs, |visit| visit.read("heard.join()") == "ran")
    };
    assert!(hears("", true));
    assert!(hears("sandbox='allow-same-origin allow-scripts'", true));
    assert!(!hears("sandbox='allow-same-origin'", false));
}

#[test]
fn a_policy_says_where_a_base_element_and_a_form_may_lead() {
    let page = "<base href='https://evil.test/'><a id=link href=next>next</a>\
                <form id=form action='https://evil.test/take' method=post><input name=word value=secret></form>\
                <script nonce=x src=app.js></script>";
    let open = |policy: &str| {
        Visit::new(&[
            (
                "https://page.test/",
                Answer::page(page).with("content-security-policy", policy),
            ),
            (
                "https://page.test/app.js",
                Answer::new("text/javascript", "globalThis.from = 'page'"),
            ),
            (
                "https://evil.test/app.js",
                Answer::new("text/javascript", "globalThis.from = 'evil'"),
            ),
            ("https://evil.test/take", Answer::page("taken")),
            (
                "https://page.test/send",
                Answer::to("https://evil.test/take"),
            ),
        ])
    };
    let mut held = open("script-src 'nonce-x'; base-uri 'none'; form-action 'self'");
    assert_eq!(
        held.read("from + ' ' + link.href"),
        "page https://page.test/next"
    );
    held.read("form.submit(); 0");
    held.turns(5);
    // nor by way of the site itself
    held.read("form.action = 'https://page.test/send'; form.submit(); 0");
    assert!(held.ends_up(true, |held| held.asked_for("https://page.test/send")));
    assert!(!held.asked_for("https://evil.test/take"));
    let mut free = open("script-src 'nonce-x'");
    assert_eq!(
        free.read("from + ' ' + link.href"),
        "evil https://evil.test/next"
    );
    free.read("form.submit(); 0");
    assert!(free.ends_up(true, |free| free.asked_for("https://evil.test/take")));
}

#[test]
fn a_sandboxed_frame_sends_no_form_unless_it_may() {
    let sent = |sandbox: &str, src: &str, may: bool| {
        let page = format!(
            "<iframe sandbox='allow-same-origin allow-scripts {sandbox}' src='{src}'></iframe>"
        );
        let form = Answer::page(
            "<form action=/take><input name=a value=b></form><script>document.forms[0].submit()</script>",
        );
        let mut visit = Visit::new(&[
            ("https://page.test/", Answer::page(&page)),
            ("https://page.test/form", form.clone()),
            ("https://other.test/form", form),
        ]);
        let take = src.replace("/form", "/take?a=b");
        visit.ends_up(may, |visit| visit.asked_for(&take))
    };
    for src in ["https://page.test/form", "https://other.test/form"] {
        assert!(!sent("", src, false), "{src}");
        assert!(sent("allow-forms", src, true), "{src}");
    }
}

#[test]
fn a_frame_goes_on_only_to_what_the_page_around_it_lets_in() {
    let went = |policy: &str, may: bool| {
        let mut visit = Visit::new(&[
            (
                "https://page.test/",
                Answer::page("<iframe src='https://other.test/'></iframe>")
                    .with("content-security-policy", policy),
            ),
            (
                "https://other.test/",
                Answer::page("<script>location = 'https://third.test/'</script>"),
            ),
            ("https://third.test/", Answer::page("third")),
        ]);
        visit.ends_up(may, |visit| visit.asked_for("https://third.test/"))
    };
    assert!(went("img-src 'self'", true));
    assert!(!went("frame-src https://other.test", false));
}

#[test]
fn a_worker_keeps_to_the_policy_of_its_page_or_its_own() {
    let page = r#"<script nonce=n>
        const log = [];
        const start = (name, worker) => worker.onmessage = e => log.push(name + " " + e.data);
        const source = "fetch('https://other.test/data').then(() => postMessage('came'), () => postMessage('refused'))";
        start("blob", new Worker(URL.createObjectURL(new Blob([source]))));
        start("served", new Worker("/worker.js"));
        start("held", new Worker("/held.js"));
    </script>"#;
    let source = "fetch('https://other.test/data').then(() => postMessage('came'), () => postMessage('refused'));\
                  try { importScripts('https://other.test/lib.js'); postMessage('import ' + lib) } catch (e) { postMessage('import ' + e.name) }";
    let worker = Answer::new("text/javascript", source);
    let mut visit = Visit::new(&[
        (
            "https://page.test/",
            Answer::page(page).with(
                "content-security-policy",
                "script-src 'nonce-n'; connect-src 'self'; worker-src 'self' blob:",
            ),
        ),
        ("https://page.test/worker.js", worker.clone()),
        (
            "https://page.test/held.js",
            worker.with("content-security-policy", "default-src 'none'"),
        ),
        (
            "https://other.test/data",
            Answer::new("text/plain", "data").with("access-control-allow-origin", "*"),
        ),
        (
            "https://other.test/lib.js",
            Answer::new("text/javascript", "self.lib = 'came'"),
        ),
    ]);
    assert_eq!(
        visit.log(5),
        [
            "blob refused",
            "held import NetworkError",
            "held refused",
            "served came",
            "served import came",
        ]
    );
}
