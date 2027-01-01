// what the pages and workers of an origin in other processes, or on threads of their own, hear of
// each other: what is set in localStorage, what goes out on a broadcast channel and who has which
// lock. the host passes it on, and puts it in one order for all of them

use super::events::ListenerTarget;
use super::navigator_apis::LockWord;
use super::*;
use crate::navigation::WorkerPacket;
use serde_json::{Value as Json, json};

// a change to one key of localStorage, or to all of them
pub(super) struct StoredChange {
    key: Option<String>,
    old: Option<String>,
    new: Option<String>,
    url: String,
    // the frame whose script made it, which hears nothing of it
    by: Option<Option<NodeId>>,
}

#[derive(Default)]
pub(super) struct Neighbors {
    // changes made here that the host has yet to put in its order. they come after what others
    // did to the same keys until then
    unheard: HashMap<Option<String>, usize>,
    stored: Vec<StoredChange>,
}

fn words(value: &Json) -> Option<String> {
    value.as_str().map(str::to_string)
}

impl StorageData {
    // changes one key, or clears all, and gives what the key held; none when nothing changed
    pub(super) fn change(
        &mut self,
        key: Option<String>,
        new: Option<String>,
    ) -> Option<Option<String>> {
        let old = self.apply(key.as_deref(), new.clone())?;
        self.changes.get_mut().push((key, new));
        Some(old)
    }

    fn apply(&mut self, key: Option<&str>, new: Option<String>) -> Option<Option<String>> {
        let Some(key) = key else {
            let held = !self.values.is_empty();
            self.values.clear();
            return held.then_some(None);
        };
        let old = match new.clone() {
            Some(value) => self.values.insert(key.to_string(), value),
            None => self.values.remove(key),
        };
        (old != new).then_some(old)
    }

    // writes what was set here into what the file holds by now, as others of the origin write to
    // it too
    pub(super) fn persist_values(&self, path: &Path) -> io::Result<()> {
        if self.changes.borrow().is_empty() && !self.outdated.get() {
            return Ok(());
        }
        let _held = disk::hold(&path.with_extension("lock"));
        let found = match disk::read(path) {
            Err(error) if error.kind() == io::ErrorKind::NotFound => Vec::new(),
            found => found?,
        };
        let mut changes = self.changes.borrow_mut();
        let bytes = if found == *self.persisted.borrow() {
            encode_storage(self)?
        } else {
            let mut all = decode_storage(&found).unwrap_or_else(|_| Self::new());
            for (key, new) in changes.iter() {
                all.apply(key.as_deref(), new.clone());
            }
            encode_storage(&all)?
        };
        if bytes != found {
            atomic_write(path, &bytes)?;
        }
        *self.persisted.borrow_mut() = bytes;
        self.outdated.set(false);
        changes.clear();
        Ok(())
    }
}

impl ScriptRuntime {
    pub(super) fn tell_neighbors(&self, head: Json, body: Vec<u8>) {
        if let Some(line) = &self.service_worker.line {
            line(WorkerPacket::with_body(head, body));
        }
    }

    // what script does to a storage area. that of a session is the tab's own
    pub(super) fn change_stored(
        &mut self,
        storage: &StorageHandle,
        key: Option<String>,
        new: Option<String>,
    ) {
        let Some(old) = storage.borrow_mut().change(key.clone(), new.clone()) else {
            return;
        };
        if !Rc::ptr_eq(storage, &self.storage_handles.0) {
            return;
        }
        let by = self.script_frame();
        let url = match by.and_then(|frame| self.frame_base(frame)) {
            Some(url) => url.to_string(),
            None => self.location.borrow().to_string(),
        };
        if self.service_worker.line.is_some() {
            self.tell_neighbors(
                json!({"do": "stored", "key": key, "old": old, "new": new, "url": url}),
                Vec::new(),
            );
            *self.neighbors.unheard.entry(key.clone()).or_default() += 1;
        }
        if !self.open_frames().is_empty() {
            self.neighbors.stored.push(StoredChange {
                key,
                old,
                new,
                url,
                by: Some(by),
            });
            self.schedule_native_task(Native::StoredDeliver);
        }
    }

    fn take_stored(&mut self, head: &Json) -> Result<(), ScriptError> {
        if self.worker_sender.is_some() {
            return Ok(());
        }
        let key = words(&head["key"]);
        if head["own"] == Json::Bool(true) {
            if let Some(count) = self.neighbors.unheard.get_mut(&key) {
                *count -= 1;
                if *count == 0 {
                    self.neighbors.unheard.remove(&key);
                }
            }
            return Ok(());
        }
        let unheard = &self.neighbors.unheard;
        let new = words(&head["new"]);
        let mut storage = self.storage_handles.0.borrow_mut();
        if unheard.contains_key(&None) {
            // all of it was cleared here after that
        } else if let Some(key) = &key {
            if !unheard.contains_key(&Some(key.clone())) {
                storage.apply(Some(key), new.clone());
            }
        } else {
            let kept: Vec<(String, String)> = (unheard.keys().flatten())
                .filter_map(|key| Some((key.clone(), storage.values.get(key)?.clone())))
                .collect();
            storage.values.clear();
            storage.values.extend(kept);
        }
        drop(storage);
        // what a page finds there already when it opens is no news to it
        if head["before"] == Json::Bool(true) {
            return Ok(());
        }
        self.neighbors.stored.push(StoredChange {
            key,
            old: words(&head["old"]),
            new,
            url: words(&head["url"]).unwrap_or_default(),
            by: None,
        });
        self.deliver_stored()?;
        Ok(())
    }

    // tells the windows of the page of changes that others made
    pub(super) fn deliver_stored(&mut self) -> Result<Value, ScriptError> {
        for change in std::mem::take(&mut self.neighbors.stored) {
            let frames = self.open_frames();
            let windows = [(None, ListenerTarget::Window)].into_iter().chain(
                (frames.into_iter())
                    .map(|(owner, window, _)| (Some(owner), ListenerTarget::Object(window))),
            );
            for (frame, window) in windows.collect::<Vec<_>>() {
                if change.by == Some(frame) {
                    continue;
                }
                let name = "storage".to_string();
                let event = self.new_event("StorageEvent", name, false, false, false, true);
                let text = |text: &Option<String>| match text {
                    Some(text) => Value::String(text.as_str().into()),
                    None => Value::Null,
                };
                event.set_field("key", text(&change.key));
                event.set_field("oldValue", text(&change.old));
                event.set_field("newValue", text(&change.new));
                event.set_field("url", Value::String(change.url.as_str().into()));
                event.set_field(
                    "storageArea",
                    Value::Storage(self.storage_handles.0.clone()),
                );
                self.dispatch(&event, window)?;
                self.drain_microtasks()?;
            }
        }
        Ok(Value::Undefined)
    }

    // values that the host holds for pages that keep nothing on this computer
    pub(super) fn take_stored_values(&mut self, values: &Json) {
        let mut storage = self.storage_handles.0.borrow_mut();
        if storage.persistence_path.is_none()
            && let Some(values) = values.as_object()
        {
            let values = values
                .iter()
                .filter_map(|(key, value)| Some((key.clone(), words(value)?)));
            storage.values.extend(values);
        }
    }

    // news from others of the origin, and whether it was such
    pub(super) fn take_neighbor_news(
        &mut self,
        packet: &WorkerPacket,
    ) -> Result<bool, ScriptError> {
        match packet.text("news") {
            "stored" => self.take_stored(&packet.head)?,
            "channel" => self.receive_neighbor_message(packet)?,
            "lock" => {
                let word = match packet.text("is") {
                    "granted" => LockWord::Granted,
                    "busy" => LockWord::Busy,
                    _ => LockWord::Stolen,
                };
                let id = packet.head["lock"].as_u64().unwrap_or_default();
                self.hear_of_lock(id, word)?;
            }
            _ => return Ok(false),
        }
        Ok(true)
    }
}
