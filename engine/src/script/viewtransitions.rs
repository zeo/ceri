// view transition lifecycle wired to document snapshot state machine

use super::object::{JsObject, ObjectClass, Property, new_object};
use super::operations::is_callable;
use super::realm::Native;
use super::*;
use std::cell::Cell;

#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum TransitionStep {
    // the rendering opportunity came: run the update callback
    Run,
    // what the callback handed back fulfilled
    Updated,
    // the callback threw or what it handed back rejected
    Failed,
    Skip,
}

pub(super) struct ViewTransition {
    callback: Value,
    update_done: PromiseHandle,
    ready: PromiseHandle,
    finished: PromiseHandle,
    skipped: Cell<bool>,
    animating: Cell<bool>,
    duration_ms: Cell<u64>,
    had_named_old: Cell<bool>,
}

impl ViewTransition {
    pub(super) fn trace(self: &Rc<Self>, tracer: &mut super::heap::Tracer) {
        if !tracer.visit_rc(self) {
            return;
        }
        tracer.trace_value(&self.callback);
        tracer.trace_promise(&self.update_done);
        tracer.trace_promise(&self.ready);
        tracer.trace_promise(&self.finished);
    }
}

fn step(transition: &Rc<ViewTransition>, step: TransitionStep) -> Native {
    Native::ViewTransition(transition.clone(), step)
}

impl ScriptRuntime {
    pub(super) fn start_view_transition(&mut self, argument: Value) -> Result<Value, ScriptError> {
        let callback = if is_callable(&argument) {
            argument
        } else if let Value::Object(_) = &argument {
            self.get_property(&argument, "update")?
        } else {
            Value::Undefined
        };
        let ready = Self::pending_promise();
        // a skipped transition's ready rejection is expected, not left unhandled
        ready.borrow_mut().handled = true;
        let transition = Rc::new(ViewTransition {
            callback,
            update_done: Self::pending_promise(),
            ready,
            finished: Self::pending_promise(),
            skipped: Cell::new(false),
            animating: Cell::new(false),
            duration_ms: Cell::new(250),
            had_named_old: Cell::new(false),
        });
        // a newer transition skips the one still under way
        if let Some((_, previous)) = self.view_transition.take() {
            self.skip_view_transition(&previous);
        }
        self.document.borrow_mut().start_view_transition(self.clock);
        let old_layout = self.measure_layout();
        if let Some(layout) = old_layout {
            match layout.capture_view_transition_snapshots() {
                Ok(old_captures) => {
                    transition
                        .had_named_old
                        .set(old_captures.iter().any(|c| c.name != "root"));
                    let captured = self
                        .document
                        .borrow_mut()
                        .capture_view_transition_old(old_captures);
                    if captured.is_err() {
                        self.skip_view_transition_with(
                            &transition,
                            "InvalidStateError",
                            "Duplicate view-transition-name",
                        );
                    }
                }
                Err(msg) => {
                    self.skip_view_transition_with(&transition, "InvalidStateError", msg);
                }
            }
        } else {
            let _ = self
                .document
                .borrow_mut()
                .capture_view_transition_old(Vec::new());
        }
        let object = new_object(JsObject::with_prototype(
            Some(self.intrinsics.hosts["ViewTransition"].clone()),
            ObjectClass::Ordinary,
        ));
        {
            let mut object = object.borrow_mut();
            for (name, promise) in [
                ("updateCallbackDone", &transition.update_done),
                ("ready", &transition.ready),
                ("finished", &transition.finished),
            ] {
                object.define(
                    name.to_string(),
                    Property::hidden(Value::Promise(promise.clone())),
                );
            }
            let skip =
                self.native_function(step(&transition, TransitionStep::Skip), "skipTransition", 0);
            object.define("skipTransition".to_string(), Property::hidden(skip));
        }
        let id = self.next_task_id;
        self.next_task_id = self.next_task_id.saturating_add(1);
        self.tasks.push(ScheduledTask {
            id,
            due: self.clock.saturating_add(self.frame_interval),
            callback: Value::builtin(Builtin::native(step(&transition, TransitionStep::Run))),
            arguments: Vec::new(),
            kind: TaskKind::AnimationFrame,
        });
        let value = Value::Object(object);
        self.view_transition = Some((value.clone(), transition));
        Ok(value)
    }

    pub(super) fn active_view_transition(&self) -> Value {
        self.view_transition
            .as_ref()
            .map_or(Value::Null, |(object, _)| object.clone())
    }

    fn skip_view_transition(&mut self, transition: &Rc<ViewTransition>) {
        self.skip_view_transition_with(transition, "AbortError", "Transition was skipped");
    }

    fn skip_view_transition_with(
        &mut self,
        transition: &Rc<ViewTransition>,
        error_name: &str,
        message: &str,
    ) {
        if transition.skipped.replace(true) {
            return;
        }
        self.document.borrow_mut().skip_view_transition();
        let reason = dom_exception(error_name, message);
        self.settle_promise(&transition.ready, PromiseOutcome::Rejected(reason));
        if transition.animating.replace(false) {
            self.settle_promise(
                &transition.finished,
                PromiseOutcome::Fulfilled(Value::Undefined),
            );
            self.end_view_transition(transition);
        }
    }

    fn end_view_transition(&mut self, transition: &Rc<ViewTransition>) {
        if self
            .view_transition
            .as_ref()
            .is_some_and(|(_, current)| Rc::ptr_eq(current, transition))
        {
            self.view_transition = None;
        }
    }

    pub(super) fn pump_view_transition(&mut self) -> Result<(), ScriptError> {
        let Some((_, transition)) = self.view_transition.clone() else {
            return Ok(());
        };
        if !transition.animating.get() {
            return Ok(());
        }
        let duration = transition.duration_ms.get();
        let still_animating = self
            .document
            .borrow_mut()
            .advance_view_transition(self.clock, duration);
        if !still_animating {
            transition.animating.set(false);
            self.settle_promise(
                &transition.finished,
                PromiseOutcome::Fulfilled(Value::Undefined),
            );
            self.end_view_transition(&transition);
            self.drain_microtasks()?;
        }
        Ok(())
    }

    pub(super) fn step_view_transition(
        &mut self,
        transition: &Rc<ViewTransition>,
        which: TransitionStep,
        settled: Value,
    ) -> Result<Value, ScriptError> {
        match which {
            TransitionStep::Skip => self.skip_view_transition(transition),
            TransitionStep::Run => {
                let result = if is_callable(&transition.callback) {
                    self.call_function(transition.callback.clone(), Value::Undefined, Vec::new())
                } else {
                    Ok(Value::Undefined)
                };
                let waited = result.and_then(|value| self.promise_resolve(value));
                match waited {
                    Ok(promise) => {
                        let fulfilled = Value::builtin(Builtin::native(step(
                            transition,
                            TransitionStep::Updated,
                        )));
                        let rejected = Value::builtin(Builtin::native(step(
                            transition,
                            TransitionStep::Failed,
                        )));
                        self.promise_then(promise, Some(&fulfilled), Some(&rejected))?;
                    }
                    Err(error) => {
                        let reason = self.take_thrown(error);
                        return self.step_view_transition(
                            transition,
                            TransitionStep::Failed,
                            reason,
                        );
                    }
                }
            }
            TransitionStep::Updated => {
                self.settle_promise(
                    &transition.update_done,
                    PromiseOutcome::Fulfilled(Value::Undefined),
                );
                if transition.skipped.get() {
                    self.settle_promise(
                        &transition.finished,
                        PromiseOutcome::Fulfilled(Value::Undefined),
                    );
                    self.end_view_transition(transition);
                    return Ok(Value::Undefined);
                }
                let new_layout = self.measure_layout();
                let Some(layout) = new_layout else {
                    let _ = self
                        .document
                        .borrow_mut()
                        .activate_view_transition(Vec::new(), self.clock);
                    let _ = self
                        .document
                        .borrow_mut()
                        .advance_view_transition(self.clock.saturating_add(250), 250);
                    self.settle_promise(
                        &transition.ready,
                        PromiseOutcome::Fulfilled(Value::Undefined),
                    );
                    self.settle_promise(
                        &transition.finished,
                        PromiseOutcome::Fulfilled(Value::Undefined),
                    );
                    self.end_view_transition(transition);
                    return Ok(Value::Undefined);
                };
                let new_captures = match layout.capture_view_transition_snapshots() {
                    Ok(captures) => captures,
                    Err(msg) => {
                        self.skip_view_transition_with(transition, "InvalidStateError", msg);
                        self.settle_promise(
                            &transition.finished,
                            PromiseOutcome::Fulfilled(Value::Undefined),
                        );
                        self.end_view_transition(transition);
                        return Ok(Value::Undefined);
                    }
                };
                let has_named =
                    transition.had_named_old.get() || new_captures.iter().any(|c| c.name != "root");
                let activated = self
                    .document
                    .borrow_mut()
                    .activate_view_transition(new_captures, self.clock);
                if let Err(msg) = activated {
                    self.skip_view_transition_with(transition, "InvalidStateError", msg);
                    self.settle_promise(
                        &transition.finished,
                        PromiseOutcome::Fulfilled(Value::Undefined),
                    );
                    self.end_view_transition(transition);
                    return Ok(Value::Undefined);
                }
                let names = self.document.borrow().view_transition_group_names();
                let (max_duration, has_author_rule, reduced_motion) =
                    self.view_transition_timing(&names);
                self.settle_promise(
                    &transition.ready,
                    PromiseOutcome::Fulfilled(Value::Undefined),
                );
                // animate across frames when named participants or author rules drive a transition
                if !reduced_motion && max_duration > 0 && (has_named || has_author_rule) {
                    transition.duration_ms.set(max_duration);
                    transition.animating.set(true);
                } else {
                    let finish_dur = max_duration.max(250);
                    let _ = self
                        .document
                        .borrow_mut()
                        .advance_view_transition(self.clock.saturating_add(finish_dur), finish_dur);
                    self.settle_promise(
                        &transition.finished,
                        PromiseOutcome::Fulfilled(Value::Undefined),
                    );
                    self.end_view_transition(transition);
                }
            }
            TransitionStep::Failed => {
                self.document.borrow_mut().skip_view_transition();
                self.settle_promise(
                    &transition.update_done,
                    PromiseOutcome::Rejected(settled.clone()),
                );
                self.settle_promise(&transition.ready, PromiseOutcome::Rejected(settled.clone()));
                self.settle_promise(&transition.finished, PromiseOutcome::Rejected(settled));
                self.end_view_transition(transition);
            }
        }
        Ok(Value::Undefined)
    }
}
