use ceri_engine::{
    AppUrl, Browser, CommandCall, CommandReply, CommandRouter, ContentScript, ContentScripts,
    NavigationError, NavigationStatus, Resource, ResourceBundle, ResourceProvider, ScriptTiming,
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
            _ => return Ok(None),
        };
        Ok(Some(Resource::new("text/html", html.as_bytes())))
    }
}

struct Scripts {
    revision: AtomicU64,
    entries: fn(u64) -> Vec<ContentScript>,
}

impl ContentScripts for Scripts {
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

    fn storage(
        &self,
        id: &str,
        url: &AppUrl,
        revision: u64,
        changed: Arc<dyn Fn(String) + Send + Sync>,
    ) -> Option<Rc<dyn CommandRouter>> {
        if id != "settings" {
            return None;
        }
        assert_eq!(url.origin(), "https://example.test");
        assert_eq!(revision, self.revision());
        Some(Rc::new(Storage {
            count: Cell::new(0),
            watching: Cell::new(false),
            changed,
        }))
    }
}

struct Storage {
    count: Cell<u64>,
    watching: Cell<bool>,
    changed: Arc<dyn Fn(String) + Send + Sync>,
}

impl CommandRouter for Storage {
    fn event(&self, window: &str, name: &str, payload: &str) {
        assert_eq!((window, name), ("settings", "changed"));
        let watch: bool = serde_json::from_str(payload).unwrap();
        assert_ne!(self.watching.replace(watch), watch);
    }

    fn invoke(&self, call: CommandCall, reply: CommandReply) {
        assert_eq!(call.window, "settings");
        assert_eq!(call.origin, "https://example.test");
        let arg: serde_json::Value = serde_json::from_str(&call.payload).unwrap();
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
                   api.getURL('/ui/icon.svg')].join();",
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
        "first,first,changed,chrome-extension://first/ui/icon.svg|second|undefined|undefined"
    );
}

#[test]
fn storage_is_only_exposed_to_the_authorized_isolated_world() {
    let (mut browser, _) = open("<body></body>", |_| {
        vec![
            script(
                "settings",
                ScriptTiming::Idle,
                "document.body.dataset.allowed = [typeof chrome.storage.local.get, typeof window.ceri].join();",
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
        "function,undefined|undefined,undefined|undefined,undefined|undefined|undefined"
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
