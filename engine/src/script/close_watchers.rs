// CloseWatcher, and the stack of what escape closes: watchers, dialogs and light dismissed
// popovers, the newest first

use super::events::ListenerTarget;
use super::object::{JsObject, ObjectClass, ObjectHandle, Property, new_object};
use super::realm::{Builder, Native};
use super::*;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum WatcherMember {
    RequestClose,
    Close,
    Destroy,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Closable {
    // an open dialog or a shown popover
    Element(NodeId),
    // a CloseWatcher, by its event target
    Watcher(u32),
}

#[derive(Default)]
pub(super) struct Closers {
    // what is open, oldest first, with the group each one closes with
    open: Vec<(Closable, usize)>,
    // user activations let one group more than the first form, each only once a group used the
    // one before it
    extra_groups: usize,
    grown: bool,
    // the ones whose cancel event is being dispatched
    asking: Vec<Closable>,
    // every watcher made, with the signal that destroys it
    made: HashMap<u32, Option<AbortSignalHandle>>,
}

impl Closers {
    pub(super) fn trace(&self, tracer: &mut super::heap::Tracer) {
        for signal in self.made.values().flatten() {
            tracer.trace_abort_signal(signal);
        }
    }

    pub(super) fn note_activation(&mut self) {
        if !std::mem::replace(&mut self.grown, true) {
            self.extra_groups += 1;
        }
    }

    pub(super) fn remove(&mut self, closable: Closable) {
        self.open.retain(|(open, _)| *open != closable);
    }

    fn contains(&self, closable: Closable) -> bool {
        self.open.iter().any(|(open, _)| *open == closable)
    }
}

pub(super) struct WatcherInterfaces {
    prototype: ObjectHandle,
}

pub(super) fn create(
    build: &Builder,
    event_target: &ObjectHandle,
    globals: &mut Vec<(&'static str, Value)>,
) -> WatcherInterfaces {
    let prototype = new_object(JsObject::with_prototype(
        Some(event_target.clone()),
        ObjectClass::Ordinary,
    ));
    for (name, member) in [
        ("requestClose", WatcherMember::RequestClose),
        ("close", WatcherMember::Close),
        ("destroy", WatcherMember::Destroy),
    ] {
        let function = build.function(Native::Watcher(member), name, 0);
        prototype.borrow_mut().define(
            name.to_string(),
            Property {
                enumerable: true,
                ..Property::data(Value::Object(function))
            },
        );
    }
    prototype.borrow_mut().define(
        symbol_key!(toStringTag).to_string(),
        Property::hidden(Value::String("CloseWatcher".into())),
    );
    let constructor = build.constructor(Native::WatcherConstructor, "CloseWatcher", 0, &prototype);
    globals.push(("CloseWatcher", Value::Object(constructor)));
    WatcherInterfaces { prototype }
}

impl ScriptRuntime {
    pub(super) fn construct_watcher(
        &mut self,
        arguments: Vec<Value>,
        new_target: Value,
    ) -> Result<Value, ScriptError> {
        let signal = match arguments.first() {
            None | Some(Value::Undefined | Value::Null) => None,
            Some(options) => match self.get_property(options, "signal")? {
                Value::Undefined => None,
                Value::AbortSignal(signal) => Some(signal),
                _ => {
                    return Err(self.type_error(
                        "Failed to construct 'CloseWatcher': Failed to read the 'signal' property from 'CloseWatcherOptions': Failed to convert value to 'AbortSignal'.",
                    ));
                }
            },
        };
        let prototype = match new_target {
            Value::Object(_) => self.prototype_from_constructor(&new_target)?,
            _ => self.intrinsics.watchers.prototype.clone(),
        };
        let object = self.new_event_target(prototype);
        let ObjectClass::EventTarget(id) = object.borrow().class else {
            unreachable!("new_event_target makes event targets")
        };
        let live = &self.event_targets;
        self.closers
            .made
            .retain(|id, _| live.get(id).is_some_and(|target| target.is_alive()));
        self.closers.made.insert(id, signal);
        self.watch_for_close(Closable::Watcher(id));
        if self.closers.contains(Closable::Watcher(id)) {
            self.held_targets.insert(id, object.clone());
        }
        Ok(Value::Object(object))
    }

    pub(super) fn call_watcher(
        &mut self,
        member: WatcherMember,
        this: Value,
    ) -> Result<Value, ScriptError> {
        let id = match &this {
            Value::Object(object) => match object.borrow().class {
                ObjectClass::EventTarget(id) if self.closers.made.contains_key(&id) => Some(id),
                _ => None,
            },
            _ => None,
        };
        let Some(id) = id else {
            return Err(self.type_error("Illegal invocation"));
        };
        match member {
            WatcherMember::RequestClose => {
                self.request_close(Closable::Watcher(id), None, None, false)?;
            }
            WatcherMember::Close => self.close_watcher(id)?,
            WatcherMember::Destroy => {
                self.closers.remove(Closable::Watcher(id));
                self.held_targets.remove(&id);
            }
        }
        Ok(Value::Undefined)
    }

    fn close_watcher(&mut self, id: u32) -> Result<(), ScriptError> {
        self.forget_closed();
        if !self.closers.contains(Closable::Watcher(id)) {
            return Ok(());
        }
        self.closers.remove(Closable::Watcher(id));
        let event = self.new_event("Event", "close".to_string(), false, false, false, true);
        self.dispatch(&event, ListenerTarget::Object(id))?;
        self.held_targets.remove(&id);
        Ok(())
    }

    // what was closed, removed or aborted without a word to the stack leaves it here
    fn forget_closed(&mut self) {
        let mut open = std::mem::take(&mut self.closers.open);
        let held: Vec<_> = open.iter().map(|(closable, _)| *closable).collect();
        open.retain(|(closable, _)| match closable {
            Closable::Element(node) => {
                self.document.borrow().is_connected(*node)
                    && (self.popovers.contains(node) || self.dialog_open(*node))
            }
            Closable::Watcher(id) => {
                self.event_targets
                    .get(id)
                    .is_some_and(|target| target.is_alive())
                    && !matches!(
                        self.closers.made.get(id),
                        Some(Some(signal)) if signal.borrow().aborted
                    )
            }
        });
        for closable in held {
            if let Closable::Watcher(id) = closable
                && !open.iter().any(|(kept, _)| *kept == closable)
            {
                self.held_targets.remove(&id);
            }
        }
        self.closers.open = open;
    }

    // a dialog closedby=none takes no part in what escape closes
    fn takes_requests(&self, closable: Closable) -> bool {
        match closable {
            Closable::Element(node) => {
                self.popovers.contains(&node) || self.closed_by(node) != "none"
            }
            Closable::Watcher(_) => true,
        }
    }

    fn closing_groups(&self) -> usize {
        let mut groups = self
            .closers
            .open
            .iter()
            .filter(|(closable, _)| self.takes_requests(*closable))
            .map(|(_, group)| *group)
            .collect::<Vec<_>>();
        groups.dedup();
        groups.len()
    }

    pub(super) fn watch_for_close(&mut self, closable: Closable) {
        self.closers.remove(closable);
        self.forget_closed();
        if let Closable::Watcher(id) = closable
            && matches!(self.closers.made.get(&id), Some(Some(signal)) if signal.borrow().aborted)
        {
            return;
        }
        let last = self.closers.open.last().map_or(0, |(_, group)| *group);
        let group = last + usize::from(self.closing_groups() <= self.closers.extra_groups);
        self.closers.open.push((closable, group));
        self.closers.grown = false;
    }

    pub(super) fn topmost_dialog(&mut self) -> Option<NodeId> {
        self.forget_closed();
        self.closers
            .open
            .iter()
            .rev()
            .find_map(|(closable, _)| match closable {
                Closable::Element(node) if !self.popovers.contains(node) => Some(*node),
                _ => None,
            })
    }

    // escape asks the newest group to close, its newest member first; whether anything took it
    pub(super) fn close_newest(&mut self) -> Result<bool, ScriptError> {
        self.forget_closed();
        let Some(newest) = self
            .closers
            .open
            .iter()
            .rev()
            .find(|(closable, _)| self.takes_requests(*closable))
            .map(|(_, group)| *group)
        else {
            return Ok(false);
        };
        let members = self
            .closers
            .open
            .iter()
            .rev()
            .filter(|(closable, group)| *group == newest && self.takes_requests(*closable))
            .map(|(closable, _)| *closable)
            .collect::<Vec<_>>();
        for closable in members {
            if !self.request_close(closable, None, None, true)? {
                break;
            }
        }
        self.closers.extra_groups = self.closers.extra_groups.saturating_sub(1);
        Ok(true)
    }

    // fires cancel and closes unless a listener refused, which on escape it can only do after
    // a user activation no refusal has used up
    pub(super) fn request_close(
        &mut self,
        closable: Closable,
        result: Option<String>,
        source: Option<NodeId>,
        by_user: bool,
    ) -> Result<bool, ScriptError> {
        self.forget_closed();
        let open = match closable {
            Closable::Element(node) => self.popovers.contains(&node) || self.dialog_open(node),
            Closable::Watcher(_) => self.closers.contains(closable),
        };
        if !open || self.closers.asking.contains(&closable) {
            return Ok(true);
        }
        let target = match closable {
            Closable::Element(node) if self.popovers.contains(&node) => {
                self.hide_popover(node, source)?;
                return Ok(true);
            }
            Closable::Element(node) => ListenerTarget::Node(node),
            Closable::Watcher(id) => ListenerTarget::Object(id),
        };
        let cancelable = !by_user
            || (self.history_activation && self.closing_groups() <= self.closers.extra_groups);
        let event = self.new_event(
            "Event",
            "cancel".to_string(),
            false,
            cancelable,
            false,
            true,
        );
        self.closers.asking.push(closable);
        let dispatched = self.dispatch(&event, target);
        self.closers.asking.pop();
        dispatched?;
        if event.canceled() {
            self.history_activation = false;
            return Ok(false);
        }
        match closable {
            Closable::Element(node) => self.close_dialog(node, result, source)?,
            Closable::Watcher(id) => self.close_watcher(id)?,
        }
        Ok(true)
    }
}
