// document.hasStorageAccess and requestStorageAccess: whether a page in a frame of another site
// has the cookies it has everywhere, which the host decides and may ask the user about

use super::*;
use std::sync::mpsc::{Receiver, TryRecvError, channel};

const REFUSED: &str = "requestStorageAccess not allowed";

// each question has a thread of its own
const MAX_ASKED: usize = 16;

struct Asked {
    answered: Receiver<bool>,
    promise: PromiseHandle,
    // whether a no is told as an error
    request: bool,
}

#[derive(Default)]
pub(super) struct StorageAccess(Vec<Asked>);

impl StorageAccess {
    pub(super) fn trace(&self, tracer: &mut heap::Tracer) {
        for asked in &self.0 {
            tracer.trace_promise(&asked.promise);
        }
    }
}

impl ScriptRuntime {
    pub(super) fn ask_storage_access(&mut self, request: bool) -> PromiseHandle {
        let promise = Self::pending_promise();
        // the user has to have done something in the frame before they are asked
        let may_ask = request && self.transiently_active();
        let provider = (self.resource_provider.as_ref()).and_then(|provider| provider.shared());
        let waker = self.socket_waker();
        let (answer, answered) = channel();
        if self.storage_access.0.len() >= MAX_ASKED {
            // the dropped sender reads as a no
            drop(answer);
        } else if let Some(provider) = provider {
            // a thread that cannot start drops the sender, which reads as a no
            let _ = std::thread::Builder::new()
                .name("ceri-storage-access".to_string())
                .spawn(move || {
                    let allowed = provider.storage_access(&[], 0, false)
                        || (may_ask && provider.storage_access(&[], 0, true));
                    let _ = answer.send(allowed);
                    if let Some(waker) = waker {
                        waker();
                    }
                });
        } else {
            let _ = answer.send(true);
        }
        self.storage_access.0.push(Asked {
            answered,
            promise: promise.clone(),
            request,
        });
        promise
    }

    pub(super) fn pump_storage_access(&mut self) -> Result<(), ScriptError> {
        if self.storage_access.0.is_empty() {
            return Ok(());
        }
        for asked in std::mem::take(&mut self.storage_access.0) {
            let allowed = match asked.answered.try_recv() {
                Err(TryRecvError::Empty) => {
                    self.storage_access.0.push(asked);
                    continue;
                }
                answer => answer.unwrap_or(false),
            };
            if let Some(provider) = self.resource_provider.as_ref().filter(|_| allowed) {
                provider.storage_access(&[], 0, false);
            }
            let outcome = match (asked.request, allowed) {
                (false, allowed) => PromiseOutcome::Fulfilled(Value::Bool(allowed)),
                (true, true) => PromiseOutcome::Fulfilled(Value::Undefined),
                (true, false) => {
                    PromiseOutcome::Rejected(dom_exception("NotAllowedError", REFUSED))
                }
            };
            self.settle_promise(&asked.promise, outcome);
        }
        self.drain_microtasks()
    }
}
