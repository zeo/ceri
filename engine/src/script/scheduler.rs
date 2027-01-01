// scheduler.postTask and yield, and the controllers whose signals carry a priority
use std::cell::Cell;

use super::events::HostEventFields;
use super::navigator_apis::{NavFunction, native};
use super::operations::{is_callable, is_primitive};
use super::*;

#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum TaskPriority {
    UserBlocking,
    UserVisible,
    Background,
}

impl TaskPriority {
    pub(super) fn parse(text: &str) -> Option<Self> {
        Some(match text {
            "user-blocking" => Self::UserBlocking,
            "user-visible" => Self::UserVisible,
            "background" => Self::Background,
            _ => return None,
        })
    }

    pub(super) fn name(self) -> &'static str {
        match self {
            Self::UserBlocking => "user-blocking",
            Self::UserVisible => "user-visible",
            Self::Background => "background",
        }
    }
}

// what makes an abort signal a TaskSignal
pub(super) struct SignalPriority {
    pub(super) current: TaskPriority,
    changing: bool,
    // the signals TaskSignal.any made to follow this one's priority
    pub(super) dependents: Vec<AbortSignalHandle>,
}

impl SignalPriority {
    fn new(current: TaskPriority) -> Box<Self> {
        Box::new(Self {
            current,
            changing: false,
            dependents: Vec::new(),
        })
    }
}

// how a posted task was scheduled, which the yields inside it go by
pub(super) struct Posting {
    priority: TaskPriority,
    // a signal whose priority counts instead, read when the task is picked
    follows: Option<AbortSignalHandle>,
    signal: Option<AbortSignalHandle>,
    continuation: bool,
}

impl Posting {
    // where the task goes among those that are due, with timers and all else at 3
    pub(super) fn rank(&self) -> u8 {
        let followed = self.follows.as_ref().and_then(signal_priority);
        match (followed.unwrap_or(self.priority), self.continuation) {
            (TaskPriority::UserBlocking, true) => 0,
            (TaskPriority::UserBlocking, false) => 1,
            (TaskPriority::UserVisible, true) => 2,
            (TaskPriority::UserVisible, false) => 3,
            (TaskPriority::Background, true) => 4,
            (TaskPriority::Background, false) => 5,
        }
    }

    pub(super) fn trace(&self, tracer: &mut heap::Tracer) {
        for signal in self.follows.iter().chain(&self.signal) {
            tracer.trace_abort_signal(signal);
        }
    }
}

pub(super) struct PostedTask {
    // undefined for a yield, which only has its promise to settle
    callback: Value,
    result: PromiseHandle,
    done: Cell<bool>,
    posting: Rc<Posting>,
    // what the signal runs on an abort, taken back once the task has run
    abort_step: RefCell<Value>,
}

impl PostedTask {
    pub(super) fn trace(self: &Rc<Self>, tracer: &mut heap::Tracer) {
        if !tracer.visit_rc(self) {
            return;
        }
        tracer.trace_value(&self.callback);
        tracer.trace_promise(&self.result);
        tracer.trace_value(&self.abort_step.borrow());
        self.posting.trace(tracer);
    }
}

pub(super) fn signal_priority(signal: &AbortSignalHandle) -> Option<TaskPriority> {
    signal.borrow().priority.as_ref().map(|it| it.current)
}

impl ScriptRuntime {
    fn task_priority(&mut self, value: Value, failed: &str) -> Result<TaskPriority, ScriptError> {
        let text = self.coerce_string(value)?;
        TaskPriority::parse(&text).ok_or_else(|| {
            self.type_error(format!(
                "{failed}The provided value '{text}' is not a valid enum value of type TaskPriority."
            ))
        })
    }

    fn task_option(
        &mut self,
        options: &Value,
        name: &str,
        failed: &str,
        dictionary: &str,
    ) -> Result<Value, ScriptError> {
        match options {
            Value::Undefined | Value::Null => Ok(Value::Undefined),
            options if is_primitive(options) => Err(self.type_error(format!(
                "{failed}The provided value is not of type '{dictionary}'."
            ))),
            options => self.get_property(options, name),
        }
    }

    pub(super) fn construct_task_controller(
        &mut self,
        arguments: &[Value],
    ) -> Result<Value, ScriptError> {
        let failed = "Failed to construct 'TaskController': ";
        let options = arguments.first().map_or(Value::Undefined, Value::resolve);
        let given = self.task_option(&options, "priority", failed, "TaskControllerInit")?;
        let priority = match given {
            Value::Undefined => TaskPriority::UserVisible,
            given => self.task_priority(
                given,
                &format!(
                    "{failed}Failed to read the 'priority' property from 'TaskControllerInit': "
                ),
            )?,
        };
        let signal = self.new_signal(Some(SignalPriority::new(priority)));
        Ok(Value::AbortController(Rc::new(RefCell::new(
            AbortControllerData { signal },
        ))))
    }

    // the priority a signal from TaskSignal.any starts with, and the signal it follows
    pub(super) fn any_signal_priority(
        &mut self,
        options: &Value,
    ) -> Result<(Box<SignalPriority>, Option<AbortSignalHandle>), ScriptError> {
        let failed = "Failed to execute 'any' on 'TaskSignal': ";
        let given = self.task_option(options, "priority", failed, "TaskSignalAnyInit")?;
        if let Value::AbortSignal(signal) = &given
            && let Some(priority) = signal_priority(signal)
        {
            return Ok((SignalPriority::new(priority), Some(signal.clone())));
        }
        let priority = match given {
            Value::Undefined => TaskPriority::UserVisible,
            given => self.task_priority(
                given,
                &format!(
                    "{failed}Failed to read the 'priority' property from 'TaskSignalAnyInit': "
                ),
            )?,
        };
        Ok((SignalPriority::new(priority), None))
    }

    pub(super) fn any_signal(
        &mut self,
        interface: &str,
        arguments: &[Value],
    ) -> Result<Value, ScriptError> {
        let Some(sources) = arguments.first().cloned() else {
            return Err(self.type_error(format!(
                "Failed to execute 'any' on '{interface}': 1 argument required, but only 0 present."
            )));
        };
        let items = self.iterate_to_vec(sources)?;
        let mut valid: Vec<AbortSignalHandle> = Vec::with_capacity(items.len());
        for item in items {
            let Value::AbortSignal(source) = item else {
                return Err(self.type_error(
                    format!("Failed to execute 'any' on '{interface}': Failed to convert value to 'AbortSignal'."),
                ));
            };
            if !valid.iter().any(|seen| Rc::ptr_eq(seen, &source)) {
                valid.push(source);
            }
        }
        let (priority, followed) = if interface == "TaskSignal" {
            let options = arguments.get(1).map_or(Value::Undefined, Value::resolve);
            let (priority, followed) = self.any_signal_priority(&options)?;
            (Some(priority), followed)
        } else {
            (None, None)
        };
        let signal = self.new_signal(priority);
        if let Some(followed) = followed
            && let Some(state) = followed.borrow_mut().priority.as_mut()
        {
            state.dependents.push(signal.clone());
        }
        if let Some(aborted) = valid.iter().find(|s| s.borrow().aborted) {
            let reason = aborted
                .borrow()
                .reason
                .clone()
                .unwrap_or_else(abort_error_value);
            self.abort_signal(signal.clone(), reason)?;
            return Ok(Value::AbortSignal(signal));
        }
        for source in valid {
            let sources = source.borrow().sources.clone();
            if sources.is_empty() {
                self.follow_signal(&source, &signal);
            }
            for source in sources.iter().filter_map(std::rc::Weak::upgrade) {
                self.follow_signal(&source, &signal);
            }
        }
        Ok(Value::AbortSignal(signal))
    }

    pub(super) fn set_task_priority(
        &mut self,
        this: &Value,
        arguments: &[Value],
    ) -> Result<Value, ScriptError> {
        let failed = "Failed to execute 'setPriority' on 'TaskController': ";
        let signal = match this {
            Value::AbortController(controller) => Some(controller.borrow().signal.clone()),
            _ => None,
        };
        let Some(signal) = signal.filter(|signal| signal_priority(signal).is_some()) else {
            return Err(self.type_error("Illegal invocation"));
        };
        let Some(given) = arguments.first() else {
            return Err(
                self.type_error(format!("{failed}1 argument required, but only 0 present."))
            );
        };
        let priority = self.task_priority(given.clone(), failed)?;
        self.change_priority(&signal, priority)?;
        Ok(Value::Undefined)
    }

    fn change_priority(
        &mut self,
        signal: &AbortSignalHandle,
        priority: TaskPriority,
    ) -> Result<(), ScriptError> {
        let (previous, dependents) = {
            let mut data = signal.borrow_mut();
            let Some(state) = data.priority.as_mut() else {
                return Ok(());
            };
            if state.changing {
                drop(data);
                return Err(self.throw_value(dom_exception(
                    "NotAllowedError",
                    "Failed to execute 'setPriority' on 'TaskController': Cannot change priority when a prioritychange event is in progress.",
                )));
            }
            if state.current == priority {
                return Ok(());
            }
            state.changing = true;
            (
                std::mem::replace(&mut state.current, priority),
                state.dependents.clone(),
            )
        };
        // the signal has to outlive the listeners it calls
        self.temp_roots.push(Value::AbortSignal(signal.clone()));
        let roots = self.temp_roots.len();
        let outcome = dependents
            .iter()
            .try_for_each(|dependent| self.change_priority(dependent, priority))
            .and_then(|()| {
                let event = self.host_event("prioritychange", HostEventFields::default());
                event.set_field("previousPriority", Value::String(previous.name().into()));
                match self.listener_target(&Value::AbortSignal(signal.clone())) {
                    Some(target) => self.dispatch(&event, target).map(|_| ()),
                    None => Ok(()),
                }
            });
        if let Some(state) = signal.borrow_mut().priority.as_mut() {
            state.changing = false;
        }
        self.temp_roots.truncate(roots - 1);
        outcome
    }

    // every failure comes back as a rejection
    pub(super) fn post_task(&mut self, arguments: &[Value]) -> Value {
        match self.try_post_task(arguments) {
            Ok(promise) => Value::Promise(promise),
            Err(error) => {
                let reason = self.take_thrown(error);
                Value::Promise(self.rejected_promise_value(reason))
            }
        }
    }

    fn try_post_task(&mut self, arguments: &[Value]) -> Result<PromiseHandle, ScriptError> {
        let failed = "Failed to execute 'postTask' on 'Scheduler': ";
        let dictionary = "SchedulerPostTaskOptions";
        let member = |name: &str| {
            format!("{failed}Failed to read the '{name}' property from '{dictionary}': ")
        };
        let Some(callback) = arguments.first() else {
            return Err(
                self.type_error(format!("{failed}1 argument required, but only 0 present."))
            );
        };
        if !is_callable(callback) {
            return Err(self.type_error(format!("{failed}parameter 1 is not of type 'Function'.")));
        }
        let options = arguments.get(1).map_or(Value::Undefined, Value::resolve);
        let delay = match self.task_option(&options, "delay", failed, dictionary)? {
            Value::Undefined => 0,
            given => {
                let number = self.coerce_number(given)?;
                let reason = if number.is_infinite() {
                    "Value is infinite and not of type 'unsigned long long'."
                } else if number.is_nan() {
                    "Value is not of type 'unsigned long long'."
                } else if !(0.0..=9_007_199_254_740_991.0).contains(&number.trunc()) {
                    "Value is outside the 'unsigned long long' value range."
                } else {
                    ""
                };
                if !reason.is_empty() {
                    return Err(self.type_error(member("delay") + reason));
                }
                number as u64
            }
        };
        let priority = match self.task_option(&options, "priority", failed, dictionary)? {
            Value::Undefined => None,
            given => Some(self.task_priority(given, &member("priority"))?),
        };
        let signal = match self.task_option(&options, "signal", failed, dictionary)? {
            Value::Undefined => None,
            Value::AbortSignal(signal) => Some(signal),
            _ => {
                return Err(
                    self.type_error(member("signal") + "Failed to convert value to 'AbortSignal'.")
                );
            }
        };
        let posting = Posting {
            priority: priority.unwrap_or(TaskPriority::UserVisible),
            follows: signal
                .clone()
                .filter(|signal| priority.is_none() && signal_priority(signal).is_some()),
            signal,
            continuation: false,
        };
        Ok(self.queue_posted(callback.clone(), posting, delay))
    }

    pub(super) fn yield_task(&mut self) -> Value {
        let posting = match &self.posting {
            Some(posting) => Posting {
                priority: posting.priority,
                follows: posting.follows.clone(),
                signal: posting.signal.clone(),
                continuation: true,
            },
            None => Posting {
                priority: TaskPriority::UserVisible,
                follows: None,
                signal: None,
                continuation: true,
            },
        };
        Value::Promise(self.queue_posted(Value::Undefined, posting, 0))
    }

    fn queue_posted(&mut self, callback: Value, posting: Posting, delay: u64) -> PromiseHandle {
        let signal = posting.signal.clone();
        if let Some(signal) = &signal
            && signal.borrow().aborted
        {
            let reason = signal.borrow().reason.clone();
            return self.rejected_promise_value(reason.unwrap_or_else(abort_error_value));
        }
        let posting = Rc::new(posting);
        let task = Rc::new(PostedTask {
            callback,
            result: Self::pending_promise(),
            done: Cell::new(false),
            posting: posting.clone(),
            abort_step: RefCell::new(Value::Undefined),
        });
        if let Some(signal) = &signal {
            let step = self.native_function(native(NavFunction::Aborted(task.clone())), "", 0);
            *task.abort_step.borrow_mut() = step.clone();
            signal.borrow_mut().steps.push(step);
        }
        let id = self.next_task_id;
        self.next_task_id = self.next_task_id.saturating_add(1);
        self.tasks.push(ScheduledTask {
            id,
            asked: 0,
            chain: 0,
            due: self.timers_from().saturating_add(delay),
            callback: Value::builtin(Builtin::native(native(NavFunction::RunTask(task.clone())))),
            arguments: Vec::new(),
            kind: TaskKind::Posted(posting),
            handle: None,
        });
        task.result.clone()
    }

    pub(super) fn run_posted(&mut self, task: &PostedTask) -> Result<(), ScriptError> {
        if task.done.replace(true) {
            return Ok(());
        }
        if let (Some(signal), Value::Object(step)) = (
            &task.posting.signal,
            task.abort_step.replace(Value::Undefined),
        ) {
            signal.borrow_mut().steps.retain(
                |held| !matches!(held, Value::Object(held) if ObjectHandle::ptr_eq(held, &step)),
            );
        }
        if matches!(task.callback, Value::Undefined) {
            self.settle_promise(&task.result, PromiseOutcome::Fulfilled(Value::Undefined));
            return Ok(());
        }
        self.posting = Some(task.posting.clone());
        let outcome = self.call_function(task.callback.clone(), Value::Undefined, Vec::new());
        self.posting = None;
        match outcome {
            Ok(value) => self.resolve_promise(&task.result, value)?,
            Err(error) => {
                let reason = self.take_thrown(error);
                self.settle_promise(&task.result, PromiseOutcome::Rejected(reason));
            }
        }
        Ok(())
    }

    pub(super) fn abort_posted(&mut self, task: &PostedTask) {
        if !task.done.replace(true) {
            let reason = (task.posting.signal.as_ref())
                .and_then(|signal| signal.borrow().reason.clone())
                .unwrap_or_else(abort_error_value);
            self.settle_promise(&task.result, PromiseOutcome::Rejected(reason));
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn run(source: &str) -> ScriptRuntime {
        let document = Rc::new(RefCell::new(Document::new()));
        let mut runtime = ScriptRuntime::new(document);
        runtime
            .execute(&format!(
                "const log = (...all) => console.log(all.join()); {source}"
            ))
            .expect("the script should run");
        runtime.advance_time(100).expect("the tasks should run");
        runtime
    }

    #[test]
    fn posted_tasks_run_by_priority_and_a_signal_can_move_one() {
        let runtime = run(r#"
            const order = [];
            const post = (name, options) => scheduler.postTask(() => order.push(name), options);
            const moving = new TaskController({ priority: "background" });
            setTimeout(() => order.push("timer"), 0);
            post("background", { priority: "background" });
            post("visible");
            post("blocking", { priority: "user-blocking" });
            post("moved", { signal: moving.signal });
            post("fixed", { signal: moving.signal, priority: "background" });
            post("late", { priority: "user-blocking", delay: 5 });
            moving.setPriority("user-blocking");
            setTimeout(() => log(order), 50);
        "#);
        assert_eq!(
            runtime.logs(),
            ["blocking,moved,timer,visible,background,fixed,late"]
        );
    }

    #[test]
    fn a_yield_keeps_the_priority_and_the_signal_of_its_task() {
        let runtime = run(r#"
            const order = [];
            const stopping = new AbortController();
            scheduler.postTask(async () => {
                order.push("a");
                await scheduler.yield();
                order.push("a2");
                await null;
                await scheduler.yield();
                order.push("a3");
            }, { priority: "background" });
            scheduler.postTask(() => order.push("b"), { priority: "background" });
            scheduler.postTask(() => order.push("v"));
            scheduler.postTask(async () => {
                await new Promise((done) => setTimeout(done, 20));
                stopping.abort("stop");
                await scheduler.yield().catch((reason) => log("yield", reason));
            }, { signal: stopping.signal }).finally(() => order.push("end"));
            setTimeout(() => log(order), 50);
        "#);
        assert_eq!(runtime.logs(), ["yield,stop", "v,a,a2,a3,b,end"]);
    }

    #[test]
    fn a_priority_change_reaches_the_signals_that_follow() {
        let runtime = run(r#"
            const tasks = new TaskController();
            const follower = TaskSignal.any([], { priority: tasks.signal });
            const heard = (name) => (event) =>
                log(name, event.constructor.name, event.previousPriority, event.target.priority);
            tasks.signal.onprioritychange = heard("source");
            follower.addEventListener("prioritychange", heard("follower"));
            tasks.setPriority("user-visible");
            tasks.setPriority("background");
            tasks.signal.onprioritychange = () => {
                try { tasks.setPriority("user-visible"); } catch (error) { log(error.name); }
            };
            tasks.setPriority("user-blocking");
            tasks.signal.onprioritychange = null;
            tasks.setPriority("background");
            log(tasks.signal.priority, tasks.signal instanceof AbortSignal,
                new AbortController().signal instanceof TaskSignal);
            try { TaskController.prototype.setPriority.call(new AbortController(), "background"); }
            catch (error) { log(error.message); }
        "#);
        assert_eq!(
            runtime.logs(),
            [
                "follower,TaskPriorityChangeEvent,user-visible,background",
                "source,TaskPriorityChangeEvent,user-visible,background",
                "follower,TaskPriorityChangeEvent,background,user-blocking",
                "NotAllowedError",
                "follower,TaskPriorityChangeEvent,user-blocking,background",
                "background,true,false",
                "Illegal invocation",
            ]
        );
    }

    #[test]
    fn signals_live_as_long_as_something_reaches_them() {
        let mut runtime = run(r#"
            globalThis.gone = new WeakRef((() => {
                const cycle = new TaskController();
                const mark = {};
                cycle.signal.addEventListener("abort", () => cycle.abort(mark));
                return mark;
            })());
            globalThis.kept = new TaskController();
            kept.signal.onabort = () => log("heard");
            scheduler.postTask(() => log("posted"), { signal: kept.signal, delay: 150 });
        "#);
        runtime.collect_garbage();
        runtime
            .execute("log(gone.deref() === undefined);")
            .expect("the first signal should be looked for");
        runtime.advance_time(100).expect("the task should run");
        runtime.collect_garbage();
        runtime
            .execute("kept.abort();")
            .expect("the second signal should abort");
        assert_eq!(runtime.logs(), ["true", "posted", "heard"]);
    }
}
