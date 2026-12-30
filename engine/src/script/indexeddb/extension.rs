use super::*;
use crate::bridge::{CommandReply, CommandResult};
use crate::script::bridge::BridgeState;
use serde_json::json;
use std::sync::mpsc::{self, Receiver, TryRecvError};

const MAX_SNAPSHOT: usize = 6 * 1024 * 1024;
const FAILED: Failure = ("UnknownError", "The extension database is unavailable");
const QUOTA: Failure = (
    "QuotaExceededError",
    "The extension database exceeds its storage limit",
);

type Reply = Receiver<CommandResult>;
type Pending<T> = Result<Option<T>, Failure>;

fn send(bridge: &BridgeState, request: serde_json::Value) -> Reply {
    let (sender, receiver) = mpsc::channel();
    bridge.send(
        "port.database",
        request.to_string(),
        CommandReply::new(0, sender),
    );
    receiver
}

fn read(reply: &Reply) -> Pending<String> {
    match reply.try_recv() {
        Ok((_, Ok(data))) => Ok(Some(data)),
        Ok((_, Err(error))) if error.message == "QuotaExceededError" => Err(QUOTA),
        Err(TryRecvError::Empty) => Ok(None),
        _ => Err(FAILED),
    }
}

#[derive(Default)]
pub(super) struct Remote {
    pub(super) lists: Vec<(PromiseHandle, Reply)>,
    by_name: BTreeMap<String, State>,
}

#[derive(Default)]
struct State {
    revision: u64,
    storage: Weak<RefCell<StorageData>>,
    transaction: Option<u32>,
    pending: Option<(u32, Reply)>,
    cancelled: bool,
    notice: Option<u32>,
}

struct Snapshot {
    retry: bool,
    version: u64,
    revision: u64,
    data: Option<String>,
}

impl Snapshot {
    fn parse(response: &str) -> Result<Self, Failure> {
        let mut value: serde_json::Value = serde_json::from_str(response).map_err(|_| FAILED)?;
        let retry = value["retry"].as_bool().unwrap_or(false);
        let (version, revision) = if retry {
            (0, 0)
        } else {
            (
                value["version"].as_u64().ok_or(FAILED)?,
                value["revision"].as_u64().ok_or(FAILED)?,
            )
        };
        let data = match value.get_mut("data").map(serde_json::Value::take) {
            Some(serde_json::Value::String(raw)) => Some(raw),
            _ => None,
        };
        Ok(Self {
            version,
            revision,
            data,
            retry,
        })
    }

    fn unpack(&self, name: &str) -> Result<Option<DatabaseRef>, Failure> {
        let Some(payload) = &self.data else {
            return Ok(None);
        };
        let bytes = base64::decode_packet(payload, MAX_SNAPSHOT).ok_or(FAILED)?;
        let database = data::decode_database(&bytes).map_err(|_| FAILED)?;
        if database.borrow().name != name || database.borrow().version != self.version {
            return Err(FAILED);
        }
        Ok(Some(database))
    }
}

impl State {
    fn request(
        &mut self,
        bridge: &BridgeState,
        target: u32,
        command: impl FnOnce(u64) -> Result<serde_json::Value, Failure>,
    ) -> Pending<String> {
        if self.cancelled || self.transaction.is_some_and(|id| id != target) {
            return Ok(None);
        }
        let (owner, reply) = match &self.pending {
            Some(pair) => pair,
            None => self
                .pending
                .insert((target, send(bridge, command(self.revision)?))),
        };
        if *owner != target {
            return Ok(None);
        }
        let answer = read(reply);
        if !matches!(answer, Ok(None)) {
            self.pending = None;
        }
        answer
    }
}

fn refresh(current: &DatabaseRef, updated: DatabaseRef) -> Result<(), Failure> {
    let old = current.borrow();
    let mut next = updated.borrow_mut();
    if old.version != next.version || old.stores.len() != next.stores.len() {
        return Err(FAILED);
    }
    for (store, fresh) in old.stores.iter().zip(&next.stores) {
        let a = store.borrow();
        let b = fresh.borrow();
        if a.name != b.name
            || a.path != b.path
            || a.auto != b.auto
            || a.indexes.len() != b.indexes.len()
            || !a.indexes.iter().zip(&b.indexes).all(|(a, b)| {
                let a = a.borrow();
                let b = b.borrow();
                a.name == b.name && a.path == b.path && a.unique == b.unique && a.multi == b.multi
            })
        {
            return Err(FAILED);
        }
    }
    // existing cursors and object stores keep their identities across transactions
    for (store, fresh) in old.stores.iter().zip(next.stores.drain(..)) {
        let mut a = store.borrow_mut();
        let mut b = fresh.borrow_mut();
        a.records = std::mem::take(&mut b.records);
        a.next = b.next;
        a.bytes = b.bytes;
        for (one, two) in a.indexes.iter().zip(&b.indexes) {
            one.borrow_mut().entries = two.borrow_mut().entries.take();
        }
    }
    Ok(())
}

impl Remote {
    pub(super) fn pending(&self) -> bool {
        !self.lists.is_empty()
            || self
                .by_name
                .values()
                .any(|state| state.cancelled || state.notice.is_some())
    }
    pub(super) fn list(&mut self, bridge: &BridgeState, promise: PromiseHandle) {
        self.lists
            .push((promise, send(bridge, json!({"op":"list"}))));
    }

    pub(super) fn open(&mut self, bridge: &BridgeState, open: &Open) -> Pending<bool> {
        let name = &open.name;
        let target = open.request.target;
        let slot = self.by_name.entry(name.clone()).or_insert_with(|| State {
            storage: Rc::downgrade(&open.storage),
            ..State::default()
        });
        let Some(response)=slot.request(bridge,target, |revision|Ok(match open.phase{
            OpenPhase::Waiting=>json!({"op":"open","name":name,"version":open.version,"delete":open.deletes,"revision":revision}),
            OpenPhase::Closing{old,new,..}=>json!({"op":"upgrade","name":name,"version":new,"old":old,"revision":revision,"target":target}),
            _=>unreachable!(),
        }))? else{return Ok(None)};
        if response == "null" && open.deletes {
            slot.revision = 0;
            return Ok(Some(true));
        }
        let update = Snapshot::parse(&response)?;
        if update.retry {
            return Ok(Some(false));
        }
        let mut storage = open.storage.borrow_mut();
        let databases = &mut storage.databases.open;
        if update.version == 0 {
            if matches!(open.phase, OpenPhase::Waiting) {
                databases.remove(name);
            }
        } else if let Some(database) = update.unpack(name)? {
            if let Some(old) = databases.get(name)
                && !live_connections(old).is_empty()
            {
                refresh(old, database)?;
            } else {
                databases.insert(name.clone(), database);
            }
        } else if slot.revision != update.revision || !databases.contains_key(name) {
            return Err(FAILED);
        }
        slot.revision = update.revision;
        Ok(Some(true))
    }

    pub(super) fn begin_upgrade(&mut self, tx: &TransactionState) {
        let slot = self
            .by_name
            .get_mut(&tx.core.database.borrow().name)
            .unwrap();
        slot.transaction = Some(tx.target);
    }

    pub(super) fn begin(
        &mut self,
        bridge: &BridgeState,
        tx: &TransactionState,
    ) -> Result<bool, Failure> {
        let name = tx.core.database.borrow().name.clone();
        let slot = self.by_name.get_mut(&name).ok_or(FAILED)?;
        if let Some(target) = slot.transaction {
            return Ok(target == tx.target);
        }
        let op = if tx.core.mode == Mode::ReadOnly {
            "read"
        } else {
            "write"
        };
        let Some(response) = slot.request(bridge, tx.target, |revision| {
            Ok(json!({
                "op":op,"name":name,"version":tx.old_version,"revision":revision,
            }))
        })?
        else {
            return Ok(false);
        };
        slot.transaction = Some(tx.target);
        let update = Snapshot::parse(&response)?;
        if update.version != tx.old_version {
            return Err(FAILED);
        }
        if let Some(database) = update.unpack(&name)? {
            refresh(&tx.core.database, database)?;
        }
        slot.revision = update.revision;
        Ok(true)
    }

    pub(super) fn commit(
        &mut self,
        bridge: &BridgeState,
        tx: &TransactionState,
    ) -> Result<bool, Failure> {
        if tx.core.mode == Mode::ReadOnly {
            return Ok(true);
        }
        let database = tx.core.database.borrow();
        let slot = self.by_name.get_mut(&database.name).ok_or(FAILED)?;
        let Some(answer)=slot.request(bridge,tx.target,|revision|{
            if !tx.core.changed(){
                return Ok(json!({"op":"cancel","name":database.name}));
            }
            if database.bytes()>MAX_SNAPSHOT{return Err(QUOTA);}
            let bytes=data::encode_database(&database).map_err(|_|FAILED)?.ok_or(FAILED)?;
            if bytes.len()>MAX_SNAPSHOT{return Err(QUOTA);}
            Ok(json!({"op":"commit","name":database.name,"revision":revision,"data":canvas::base64(&bytes)}))
        })? else{return Ok(false);};
        if answer != "null" {
            slot.revision = answer.parse().map_err(|_| FAILED)?;
        }
        Ok(true)
    }

    pub(super) fn finish(&mut self, bridge: &BridgeState, tx: &TransactionState) {
        let name = &tx.core.database.borrow().name;
        let Some(slot) = self.by_name.get_mut(name) else {
            return;
        };
        if slot.transaction == Some(tx.target) {
            if tx.aborted.get() && tx.core.mode != Mode::ReadOnly {
                drop(send(bridge, json!({"op":"cancel","name":name})));
            }
            slot.transaction = None;
        } else if slot
            .pending
            .as_ref()
            .is_some_and(|(id, _)| *id == tx.target)
        {
            if tx.core.mode == Mode::ReadOnly {
                slot.pending = None;
            } else {
                slot.cancelled = true;
            }
        }
    }
}

impl ScriptRuntime {
    pub(crate) fn enable_extension_databases(&mut self) {
        self.indexed_db.remote = Some(Box::default());
    }

    pub(super) fn poll_database_open(&mut self, index: usize) -> Result<Option<bool>, ScriptError> {
        let Some(remote) = &mut self.indexed_db.remote else {
            return Ok(None);
        };
        let open = &self.indexed_db.opens[index];
        match remote.open(self.bridge.as_ref().unwrap(), open) {
            Ok(None) => Ok(Some(false)),
            Ok(Some(false)) => {
                self.indexed_db.opens[index].phase = OpenPhase::Waiting;
                Ok(Some(true))
            }
            Ok(Some(true)) => Ok(None),
            Err(error) => {
                if matches!(open.phase, OpenPhase::Closing { new: Some(_), .. }) {
                    drop(send(
                        self.bridge.as_ref().unwrap(),
                        json!({"op":"cancel","name":open.name}),
                    ));
                }
                let target = open.request.target;
                self.idb_finish_open(index, Err(exception(error)));
                self.idb_event("error", target)?;
                Ok(Some(true))
            }
        }
    }

    pub(super) fn remote_database_lists(&mut self) -> bool {
        let Some(remote) = &mut self.indexed_db.remote else {
            return false;
        };
        let mut done = Vec::new();
        remote.lists.retain(|(promise, reply)| {
            match read(reply) {
                Ok(None) => return true,
                Ok(Some(data)) => done.push((
                    promise.clone(),
                    serde_json::from_str::<Vec<(String, u64)>>(&data).ok(),
                )),
                Err(_) => done.push((promise.clone(), None)),
            }
            false
        });
        let changed = !done.is_empty();
        for (promise, result) in done {
            let outcome = match result {
                Some(entries) => PromiseOutcome::Fulfilled(self.idb_database_list(entries)),
                None => PromiseOutcome::Rejected(exception(FAILED)),
            };
            self.settle_promise(&promise, outcome);
        }
        changed
    }

    pub(super) fn release_databases(&mut self) {
        let db = &mut self.indexed_db;
        let Some(remote) = &mut db.remote else {
            return;
        };
        let Some(bridge) = self.bridge.as_ref() else {
            return;
        };
        remote.by_name.retain(|name, state| {
            if state.cancelled
                && let Some((_, reply)) = &state.pending
            {
                match read(reply) {
                    Ok(None) => return true,
                    Ok(Some(_)) => drop(send(bridge, json!({"op":"cancel","name":name}))),
                    Err(_) => {}
                }
                state.pending = None;
                state.cancelled = false;
            }
            let mut active = false;
            for connection in db.connections.iter().filter_map(Weak::upgrade) {
                if connection.is_open() && connection.database.borrow().name == *name {
                    active = true;
                    if state.notice.is_none() || !connection.notices.borrow().is_empty() {
                        return true;
                    }
                }
            }
            let notice = state.notice.take();
            if active {
                drop(send(
                    bridge,
                    json!({"op":"observed","name":name,"target":notice}),
                ));
                return true;
            }
            let keep = state.pending.is_some() || db.opens.iter().any(|open| open.name == *name);
            if !keep || notice.is_some() {
                drop(send(bridge, json!({"op":"close","name":name})));
            }
            if !keep && let Some(storage) = state.storage.upgrade() {
                storage.borrow_mut().databases.open.remove(name);
            }
            keep
        });
    }

    pub(crate) fn database_notice(&mut self, payload: &str) -> Result<usize, ScriptError> {
        let Some(remote) = &mut self.indexed_db.remote else {
            return Ok(0);
        };
        let notice: serde_json::Value =
            serde_json::from_str(payload).map_err(|_| runtime_error("invalid database event"))?;
        let (Some(name), Some(old)) = (notice["name"].as_str(), notice["old"].as_u64()) else {
            return Ok(0);
        };
        let new = notice["new"].as_u64();
        if let Some(target) = notice["blocked"]
            .as_u64()
            .and_then(|v| u32::try_from(v).ok())
        {
            if let Some(open) = self
                .indexed_db
                .opens
                .iter_mut()
                .find(|o| o.request.target == target && o.name == name)
                && let OpenPhase::Closing { blocked, .. } = &mut open.phase
                && !std::mem::replace(blocked, true)
            {
                self.idb_version_event("blocked", target, old, new)?;
                return Ok(1);
            }
            return Ok(0);
        }
        let Some(state) = remote.by_name.get_mut(name) else {
            return Ok(0);
        };
        state.notice = notice["change"]
            .as_u64()
            .and_then(|v| u32::try_from(v).ok());
        let mut count = 0;
        for connection in self.indexed_db.connections.iter().filter_map(Weak::upgrade) {
            if !connection.closed.get() && connection.database.borrow().name == name {
                connection.notices.borrow_mut().push((old, new));
                count += 1;
            }
        }
        self.schedule_indexed_db();
        Ok(count)
    }
}
