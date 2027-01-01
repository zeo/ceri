// databases that other pages and workers of the origin use as well. whose turn it is to read or
// write is for the host to say, and what is in them goes by the file each has. whoever is alone
// with a database asks for nothing but to open it

use super::*;
use crate::navigation::WorkerPacket;
use serde_json::{Value as Json, json};

const FAILED: Failure = ("UnknownError", "The database is out of reach");

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
enum Manner {
    // nothing here has it open
    #[default]
    Away,
    Alone,
    // others want it too, and get it once what runs here is done
    Yielding,
    Among,
}

struct Asked {
    id: u64,
    op: &'static str,
    // the request or transaction it is for, none when that is over already
    target: Option<u32>,
    answer: Option<WorkerPacket>,
}

#[derive(Default)]
struct Slot {
    storage: Weak<RefCell<StorageData>>,
    manner: Manner,
    asked: Option<Asked>,
    // the transactions that may run: any number alone, and one among others
    running: Vec<u32>,
    // the connections here are hearing of a version that somebody else wants
    notice: bool,
    // it was deleted and made again while nobody else could see
    anew: bool,
}

#[derive(Default)]
pub(super) struct Shared {
    slots: BTreeMap<String, Slot>,
    lists: HashMap<u64, PromiseHandle>,
}

impl Shared {
    pub(super) fn trace(&self, tracer: &mut super::heap::Tracer) {
        for promise in self.lists.values() {
            tracer.trace_promise(promise);
        }
    }

    pub(super) fn is_busy(&self) -> bool {
        !self.lists.is_empty()
            || (self.slots.values())
                .any(|slot| slot.asked.is_some() || slot.manner == Manner::Yielding)
    }
}

impl ScriptRuntime {
    pub(crate) fn share_databases(&mut self) {
        self.indexed_db.shared = Some(Box::default());
    }

    fn tell_base(&self, name: &str, op: &str, mut head: Json, body: Vec<u8>) {
        head["do"] = "base".into();
        head["base"] = name.into();
        head["op"] = op.into();
        if let Some(line) = &self.service_worker.line {
            line(WorkerPacket::with_body(head, body));
        }
    }

    // what the host says to a request or transaction; it is asked the first time
    fn base_answer(
        &mut self,
        name: &str,
        target: u32,
        op: &'static str,
        question: impl FnOnce() -> Json,
    ) -> Option<WorkerPacket> {
        let slot = self.indexed_db.shared.as_mut()?.slots.get_mut(name)?;
        if let Some(asked) = &mut slot.asked {
            let answer = match asked.target == Some(target) {
                true => asked.answer.take()?,
                false => return None,
            };
            slot.asked = None;
            return Some(answer);
        }
        let id = self.service_worker.next_ask();
        slot.asked = Some(Asked {
            id,
            op,
            target: Some(target),
            answer: None,
        });
        let mut head = question();
        let storage = slot.storage.upgrade();
        if let Some((writing, size)) =
            storage.and_then(|storage| storage.borrow().databases.known(name))
        {
            head["writing"] = writing.into();
            head["size"] = size.into();
        }
        head["ask"] = id.into();
        self.tell_base(name, op, head, Vec::new());
        None
    }

    // brings the database here up to what the answer says there is
    fn take_base(&mut self, name: &str, storage: &StorageHandle, answer: WorkerPacket) -> bool {
        if !answer.head["error"].is_null() {
            return false;
        }
        let writing = answer.head["writing"].as_u64().unwrap_or_default();
        let mut storage = storage.borrow_mut();
        let sent = match storage.databases.directory() {
            Some(_) => None,
            None => Some((answer.head["whole"] == Json::Bool(true), answer.body)),
        };
        let caught_up = storage.databases.catch_up(name, writing, sent);
        drop(storage);
        match caught_up {
            Ok(()) => true,
            Err(error) => {
                self.report(format!("the database {name} could not be read: {error}"));
                false
            }
        }
    }

    // ends a right to the database, once others can read what was done with it
    fn let_go_of_base(&mut self, name: &str, op: &str) {
        let Some(slot) = (self.indexed_db.shared.as_mut()).and_then(|it| it.slots.get_mut(name))
        else {
            return;
        };
        let replaced = std::mem::take(&mut slot.anew);
        let mut version = 0;
        let handed = slot.storage.upgrade().map(|storage| {
            let databases = &storage.borrow().databases;
            version = databases.version(name);
            databases.remove_deleted()?;
            databases.hand_over(name)
        });
        let (anew, left) = match handed {
            Some(Ok(handed)) => handed,
            Some(Err(error)) => {
                self.report(format!("the database {name} could not be written: {error}"));
                (true, Vec::new())
            }
            None => (false, Vec::new()),
        };
        let head = json!({"anew": anew || replaced, "version": version});
        self.tell_base(name, op, head, left);
    }

    pub(super) fn poll_shared_open(&mut self, index: usize) -> Result<Option<bool>, ScriptError> {
        let Some(shared) = &mut self.indexed_db.shared else {
            return Ok(None);
        };
        let open = &self.indexed_db.opens[index];
        let (name, target, storage) =
            (open.name.clone(), open.request.target, open.storage.clone());
        let change = match open.phase {
            OpenPhase::Closing { old, new, .. } => Some((old, new)),
            _ => None,
        };
        let slot = shared.slots.entry(name.clone()).or_default();
        slot.storage = Rc::downgrade(&storage);
        match slot.manner {
            Manner::Alone => return Ok(None),
            Manner::Yielding => return Ok(Some(false)),
            Manner::Away | Manner::Among => {}
        }
        let answer = match change {
            None => self.base_answer(&name, target, "open", || json!({})),
            Some((old, new)) => {
                self.base_answer(&name, target, "change", || json!({"old": old, "new": new}))
            }
        };
        let Some(answer) = answer else {
            return Ok(Some(false));
        };
        let alone = answer.head["alone"] == Json::Bool(true);
        let taken = self.take_base(&name, &storage, answer);
        let shared = self.indexed_db.shared.as_mut().expect("checked above");
        let slot = shared.slots.get_mut(&name).expect("made above");
        if change.is_none() {
            slot.manner = if alone { Manner::Alone } else { Manner::Among };
        }
        if !taken {
            if change.is_some() {
                self.let_go_of_base(&name, "changed");
            }
            self.idb_finish_open(index, Err(exception(FAILED)));
            self.idb_event("error", target)?;
            return Ok(Some(true));
        }
        // somebody else changed it first
        let version = storage.borrow().databases.version(&name);
        if change.is_some_and(|(old, _)| old != version) {
            self.let_go_of_base(&name, "changed");
            self.indexed_db.opens[index].phase = OpenPhase::Waiting;
            return Ok(Some(true));
        }
        Ok(None)
    }

    // whether a transaction may run now, for which the host is asked where others could
    pub(super) fn begin_shared(&mut self, transaction: &TransactionState) -> Result<bool, Failure> {
        let Some(shared) = &mut self.indexed_db.shared else {
            return Ok(true);
        };
        let name = transaction.core.database.borrow().name.clone();
        let target = transaction.target;
        let Some(slot) = shared.slots.get_mut(&name) else {
            return Ok(true);
        };
        if slot.running.contains(&target) {
            return Ok(true);
        }
        match slot.manner {
            Manner::Alone => {
                slot.running.push(target);
                return Ok(true);
            }
            Manner::Among if slot.running.is_empty() => {}
            _ => return Ok(false),
        }
        let Some(storage) = slot.storage.upgrade() else {
            return Err(FAILED);
        };
        let writes = transaction.core.mode != Mode::ReadOnly;
        let Some(answer) = self.base_answer(&name, target, "begin", || json!({"write": writes}))
        else {
            return Ok(false);
        };
        let taken = self.take_base(&name, &storage, answer);
        let shared = self.indexed_db.shared.as_mut().expect("checked above");
        let slot = shared.slots.get_mut(&name).expect("looked up above");
        slot.running.push(target);
        if taken { Ok(true) } else { Err(FAILED) }
    }

    // the transaction that changes the version has the right its request was given
    pub(super) fn begin_shared_upgrade(&mut self, transaction: &TransactionState) {
        if let Some(shared) = &mut self.indexed_db.shared
            && let Some(slot) = (shared.slots).get_mut(&transaction.core.database.borrow().name)
        {
            slot.running.push(transaction.target);
        }
    }

    // a database is gone, before anybody else can look
    pub(super) fn shared_deletion(&mut self, name: &str) {
        let Some(slot) = (self.indexed_db.shared.as_mut()).and_then(|it| it.slots.get_mut(name))
        else {
            return;
        };
        slot.anew = true;
        if slot.manner == Manner::Among {
            self.let_go_of_base(name, "changed");
        }
    }

    pub(super) fn finish_shared(&mut self, transaction: &TransactionState) {
        let Some(shared) = &mut self.indexed_db.shared else {
            return;
        };
        let name = transaction.core.database.borrow().name.clone();
        let target = transaction.target;
        let Some(slot) = shared.slots.get_mut(&name) else {
            return;
        };
        if let Some(at) = slot.running.iter().position(|running| *running == target) {
            slot.running.remove(at);
            if slot.manner == Manner::Among {
                let op = match transaction.core.mode {
                    Mode::Upgrade => "changed",
                    _ => "end",
                };
                self.let_go_of_base(&name, op);
            }
        } else if let Some(asked) = &mut slot.asked
            && asked.target == Some(target)
        {
            asked.target = None;
            if asked.answer.is_some() {
                slot.asked = None;
                self.let_go_of_base(&name, "end");
            }
        }
    }

    // gives up what nobody here uses any more, and tells what was heard
    pub(super) fn release_shared(&mut self) {
        let Some(shared) = &self.indexed_db.shared else {
            return;
        };
        let names: Vec<String> = shared.slots.keys().cloned().collect();
        for name in names {
            let connections: Vec<_> = (self.indexed_db.connections.iter())
                .filter_map(Weak::upgrade)
                .filter(|it| it.is_open() && it.database.borrow().name == name)
                .collect();
            let hears = connections.iter().any(|it| !it.notices.borrow().is_empty());
            let wanted = !connections.is_empty()
                || self.indexed_db.opens.iter().any(|open| open.name == name);
            let shared = self.indexed_db.shared.as_mut().expect("checked above");
            let slot = shared.slots.get_mut(&name).expect("listed above");
            let heard = slot.notice && !hears;
            slot.notice &= hears;
            let idle = slot.running.is_empty();
            let yields = slot.manner == Manner::Yielding && idle;
            if yields {
                slot.manner = Manner::Among;
            }
            let leaves = !wanted
                && idle
                && slot.asked.is_none()
                && matches!(slot.manner, Manner::Alone | Manner::Among);
            if leaves {
                slot.manner = Manner::Away;
            }
            if yields {
                self.let_go_of_base(&name, "shared");
            }
            if heard {
                self.tell_base(&name, "heard", json!({}), Vec::new());
            }
            if leaves {
                self.let_go_of_base(&name, "close");
            }
        }
    }

    pub(super) fn list_shared(&mut self) -> Option<PromiseHandle> {
        let shared = self.indexed_db.shared.as_mut()?;
        let id = self.service_worker.next_ask();
        let promise = Self::pending_promise();
        shared.lists.insert(id, promise.clone());
        self.tell_base("", "list", json!({"ask": id}), Vec::new());
        Some(promise)
    }

    pub(in crate::script) fn database_news(
        &mut self,
        packet: WorkerPacket,
    ) -> Result<(), ScriptError> {
        let Some(shared) = &mut self.indexed_db.shared else {
            return Ok(());
        };
        let answered = packet.head["answer"].as_u64();
        if let Some(promise) = answered.and_then(|id| shared.lists.remove(&id)) {
            let entries = (packet.head["bases"].as_array().into_iter().flatten())
                .filter_map(|base| Some((base[0].as_str()?.to_string(), base[1].as_u64()?)))
                .collect();
            let list = self.idb_database_list(entries);
            self.settle_promise(&promise, PromiseOutcome::Fulfilled(list));
            return Ok(());
        }
        let name = packet.text("base").to_string();
        let Some(slot) = shared.slots.get_mut(&name) else {
            return Ok(());
        };
        if let Some(id) = answered {
            let Some(asked) = slot.asked.as_mut().filter(|asked| asked.id == id) else {
                return Ok(());
            };
            if asked.target.is_some() {
                asked.answer = Some(packet);
            } else if slot.asked.take().is_some_and(|asked| asked.op == "begin") {
                self.let_go_of_base(&name, "end");
            }
        } else {
            let (old, new) = (
                packet.head["old"].as_u64().unwrap_or_default(),
                packet.head["new"].as_u64(),
            );
            match packet.text("op") {
                "share" => slot.manner = Manner::Yielding,
                "version" => {
                    slot.notice = true;
                    for connection in self.indexed_db.connections.iter().filter_map(Weak::upgrade) {
                        if !connection.closed.get() && connection.database.borrow().name == name {
                            connection.notices.borrow_mut().push((old, new));
                        }
                    }
                }
                "blocked" => {
                    let waiting = (self.indexed_db.opens.iter_mut()).find(|open| open.name == name);
                    if let Some(open) = waiting
                        && let OpenPhase::Closing { old, new, blocked } = &mut open.phase
                        && !std::mem::replace(blocked, true)
                    {
                        let (target, old, new) = (open.request.target, *old, *new);
                        self.idb_version_event("blocked", target, old, new)?;
                    }
                }
                _ => {}
            }
        }
        self.schedule_indexed_db();
        Ok(())
    }
}
