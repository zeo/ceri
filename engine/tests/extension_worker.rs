use ceri_engine::{CommandCall, CommandReply, CommandRouter, ExtensionWorker, ScriptError};
use serde_json::{Value, json};
use std::cell::RefCell;
use std::rc::Rc;
use std::time::{Duration, Instant};

const ID: &str = "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa";

#[derive(Default)]
struct Host {
    responses: RefCell<Vec<Value>>,
    subscriptions: RefCell<Vec<bool>>,
    read: RefCell<Option<CommandReply>>,
}

impl CommandRouter for Host {
    fn invoke(&self, call: CommandCall, reply: CommandReply) {
        assert_eq!(call.window, ID);
        assert_eq!(call.origin, format!("chrome-extension://{ID}"));
        assert_eq!(call.command, "get");
        assert_eq!(call.payload, r#""theme""#);
        assert!(self.read.replace(Some(reply)).is_none());
    }

    fn event(&self, window: &str, name: &str, payload: &str) {
        assert_eq!(window, ID);
        match name {
            "response" => self
                .responses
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
    permissions: &[&str],
) -> Result<(ExtensionWorker, Rc<Host>), ScriptError> {
    let entry = files[0].0;
    let mut manifest = json!({
        "manifest_version": 3, "name": "Colors", "version": "2",
        "permissions": permissions,
        "background": {"service_worker": entry}
    });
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
    start(&[("worker.js", code)], false, &[]).unwrap()
}

fn message(worker: &mut ExtensionWorker, id: u64, message: &str) {
    let request = json!({"id": id, "message": message, "sender": {"id": ID, "tab": {"id": 13}}});
    worker.dispatch("message", &request.to_string()).unwrap();
    worker.pump().unwrap();
}

#[test]
fn worker_globals_are_isolated_from_pages_and_host_commands() {
    let (mut worker, host) = classic(
        "const denied = fn => { try { fn(); return false; } catch { return true; } };
         const exposed = ['window', 'document', 'localStorage', 'sessionStorage', 'ceri',
                          'Worker', 'WebSocket', 'XMLHttpRequest', 'postMessage', 'close',
                          'indexedDB', 'caches', 'WebAssembly', 'showOpenFilePicker', 'showSaveFilePicker', 'showDirectoryPicker']
             .filter(name => typeof globalThis[name] !== 'undefined');
         chrome.runtime.onMessage.addListener((message, sender, reply) => reply([
             self === globalThis, exposed, typeof navigator.storage, typeof chrome.storage, chrome.runtime.id, chrome.runtime.getManifest().name,
             chrome.runtime.getURL('/ui/color.png'), denied(() => eval('1')), denied(() => new Function(''))
         ]));",
    );
    message(&mut worker, 1, "inspect");
    assert_eq!(
        host.responses.take(),
        [json!({"id": 1, "value": [
            true, [], "undefined", "undefined", ID, "Colors", format!("chrome-extension://{ID}/ui/color.png"), true, true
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
            &[],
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
            start(&[("worker.js", code), ("shared.js", "")], module, &[]).is_err(),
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
        &[],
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
    let (mut worker, host) = start(&[("worker.js", source)], false, &["storage"]).unwrap();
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
