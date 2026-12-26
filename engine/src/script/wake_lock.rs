use super::object::{JsObject, ObjectClass, ObjectHandle, new_object};
use super::*;

#[derive(Clone, Copy)]
pub(super) enum WakeLockMember {
    Request,
    Released,
    Type,
    Release,
}

#[derive(Default)]
pub(super) struct WakeLocks {
    host: Option<Rc<dyn crate::navigation::ScreenWake>>,
    // the sentinels not yet released, which the page need not hold on to
    held: Vec<ObjectHandle>,
    // the screen may sleep again once this is dropped
    awake: Option<Box<dyn std::any::Any>>,
}

impl WakeLocks {
    pub(super) fn is_idle(&self) -> bool {
        self.held.is_empty()
    }

    pub(super) fn trace(&self, tracer: &mut heap::Tracer) {
        for sentinel in &self.held {
            tracer.mark_object(sentinel.clone());
        }
    }
}

impl ScriptRuntime {
    pub(crate) fn set_screen_wake(&mut self, host: Option<Rc<dyn crate::navigation::ScreenWake>>) {
        self.wake_locks.host = host;
    }

    pub(super) fn wake_lock_permission(&self) -> &'static str {
        match self.wake_locks.host {
            Some(_) => "granted",
            None => "denied",
        }
    }

    pub(super) fn call_wake_lock(
        &mut self,
        member: WakeLockMember,
        this: &Value,
        kind: &Value,
    ) -> Result<Value, ScriptError> {
        if matches!(member, WakeLockMember::Request) {
            return self.request_wake_lock(this, kind);
        }
        let sentinel = match this.resolve() {
            Value::Object(object)
                if matches!(object.borrow().class, ObjectClass::EventTarget(_))
                    && self.implements(&Value::Object(object.clone()), "WakeLockSentinel") =>
            {
                object
            }
            _ if matches!(member, WakeLockMember::Release) => {
                return Ok(Value::Promise(self.rejected_promise(
                    "Failed to execute 'release' on 'WakeLockSentinel': Illegal invocation",
                )));
            }
            _ => return Err(self.type_error("Illegal invocation")),
        };
        Ok(match member {
            WakeLockMember::Type => Value::String("screen".into()),
            WakeLockMember::Released => Value::Bool(
                !self
                    .wake_locks
                    .held
                    .iter()
                    .any(|held| ObjectHandle::ptr_eq(held, &sentinel)),
            ),
            WakeLockMember::Release | WakeLockMember::Request => {
                self.release_wake_lock(&sentinel)?;
                Value::Promise(self.fulfilled_promise(Value::Undefined))
            }
        })
    }

    fn request_wake_lock(&mut self, this: &Value, kind: &Value) -> Result<Value, ScriptError> {
        const FAILED: &str = "Failed to execute 'request' on 'WakeLock': ";
        let genuine = matches!(this.resolve(), Value::Object(object)
            if self.is_any_realms(&object, |realm| Some(&realm.navigator_apis.wake_lock)));
        if !genuine {
            let reason = format!("{FAILED}Illegal invocation");
            return Ok(Value::Promise(self.rejected_promise(reason)));
        }
        if !matches!(kind, Value::Undefined) {
            let kind = self.coerce_string(kind.clone())?;
            if kind != "screen" {
                return Ok(Value::Promise(self.rejected_promise(format!(
                    "{FAILED}The provided value '{kind}' is not a valid enum value of type WakeLockType."
                ))));
            }
        }
        if let Err(reason) = self.keep_awake() {
            let reason = dom_exception("NotAllowedError", &format!("{FAILED}{reason}"));
            return Ok(Value::Promise(self.rejected_promise_value(reason)));
        }
        let prototype = self.intrinsics.navigator_apis.wake_lock_sentinel.clone();
        let sentinel = self.new_event_target(prototype);
        self.wake_locks.held.push(sentinel.clone());
        Ok(Value::Promise(
            self.fulfilled_promise(Value::Object(sentinel)),
        ))
    }

    fn keep_awake(&mut self) -> Result<(), String> {
        let Some(host) = self.wake_locks.host.clone() else {
            return Err("Wake Lock permission request denied".to_string());
        };
        if !self.visible {
            return Err("The requesting page is not visible".to_string());
        }
        if self.wake_locks.awake.is_none() {
            self.wake_locks.awake = Some(host.keep_awake()?);
        }
        Ok(())
    }

    fn release_wake_lock(&mut self, sentinel: &ObjectHandle) -> Result<(), ScriptError> {
        let locks = &mut self.wake_locks;
        let Some(index) = locks
            .held
            .iter()
            .position(|held| ObjectHandle::ptr_eq(held, sentinel))
        else {
            return Ok(());
        };
        locks.held.remove(index);
        if locks.held.is_empty() {
            locks.awake = None;
        }
        let ObjectClass::EventTarget(id) = sentinel.borrow().class else {
            return Ok(());
        };
        self.fire(
            ListenerTarget::Object(id),
            "release",
            HostEventFields::default(),
        )?;
        Ok(())
    }

    // a page out of sight keeps no screen on
    pub(super) fn release_wake_locks(&mut self) -> Result<(), ScriptError> {
        for sentinel in self.wake_locks.held.clone() {
            self.release_wake_lock(&sentinel)?;
        }
        Ok(())
    }
}

pub(super) fn instance(prototype: &ObjectHandle) -> ObjectHandle {
    new_object(JsObject::with_prototype(
        Some(prototype.clone()),
        ObjectClass::Ordinary,
    ))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::dom::Document;

    struct Screen(Rc<std::cell::Cell<i32>>);

    struct Awake(Rc<std::cell::Cell<i32>>);

    impl Drop for Awake {
        fn drop(&mut self) {
            self.0.set(self.0.get() - 1);
        }
    }

    impl crate::navigation::ScreenWake for Screen {
        fn keep_awake(&self) -> Result<Box<dyn std::any::Any>, String> {
            self.0.set(self.0.get() + 1);
            Ok(Box::new(Awake(self.0.clone())))
        }
    }

    fn page(awake: Option<&Rc<std::cell::Cell<i32>>>) -> ScriptRuntime {
        let document = Document::parse("<p>").expect("the page parses");
        let mut runtime = ScriptRuntime::new(Rc::new(RefCell::new(document)));
        runtime.set_screen_wake(awake.map(|count| Rc::new(Screen(count.clone())) as _));
        runtime
            .execute(
                "const no = error => console.log(error.name + ': ' + error.message);
                navigator.permissions.query({name: 'screen-wake-lock'}).then(s => console.log(s.state));",
            )
            .expect("the page runs");
        runtime
    }

    #[test]
    fn the_screen_stays_on_until_the_last_lock_is_released() {
        let count = Rc::new(std::cell::Cell::new(0));
        let mut runtime = page(Some(&count));
        runtime
            .execute(
                "let s, t; (async () => {
                    s = await navigator.wakeLock.request();
                    t = await navigator.wakeLock.request('screen');
                    console.log(String(s), s.type, s.released, s === t, s instanceof WakeLockSentinel);
                    s.onrelease = event => console.log(event.type, event.target === s, s.released);
                })();",
            )
            .expect("the page runs");
        assert_eq!(count.get(), 1);
        runtime
            .execute("s.release().then(() => console.log('done')); s.release(); console.log('called', t.released)")
            .expect("the page runs");
        assert_eq!(count.get(), 1);
        assert_eq!(
            runtime.logs(),
            [
                "granted",
                "[object WakeLockSentinel] screen false false true",
                "release true true",
                "called false",
                "done",
            ]
        );
        runtime.execute("t.release()").expect("the page runs");
        assert_eq!(count.get(), 0);
    }

    #[test]
    fn a_page_out_of_sight_loses_its_locks_and_gets_no_new_one() {
        let count = Rc::new(std::cell::Cell::new(0));
        let mut runtime = page(Some(&count));
        runtime
            .execute(
                "navigator.wakeLock.request().then(s => { s.onrelease = () => console.log('release'); });
                document.onvisibilitychange = () => {
                    console.log(document.visibilityState);
                    navigator.wakeLock.request().catch(no);
                };",
            )
            .expect("the page runs");
        assert_eq!(count.get(), 1);
        runtime.set_visible(false).expect("the page hides");
        assert_eq!(count.get(), 0);
        assert_eq!(
            runtime.logs(),
            [
                "granted",
                "release",
                "hidden",
                "NotAllowedError: Failed to execute 'request' on 'WakeLock': The requesting page is not visible",
            ]
        );
        runtime.set_visible(true).expect("the page shows");
        assert_eq!(count.get(), 1);
        drop(runtime);
        assert_eq!(count.get(), 0);
    }

    #[test]
    fn a_host_that_cannot_keep_the_screen_on_refuses() {
        let mut runtime = page(None);
        runtime
            .execute(
                "navigator.wakeLock.request().catch(no);
                navigator.wakeLock.request('system').catch(no);
                WakeLock.prototype.request.call({}).catch(no);
                try { WakeLockSentinel.prototype.released; } catch (error) { no(error); }",
            )
            .expect("the page runs");
        let mut logs = runtime.logs().to_vec();
        logs.sort();
        assert_eq!(
            logs,
            [
                "NotAllowedError: Failed to execute 'request' on 'WakeLock': Wake Lock permission request denied",
                "TypeError: Failed to execute 'request' on 'WakeLock': Illegal invocation",
                "TypeError: Failed to execute 'request' on 'WakeLock': The provided value 'system' is not a valid enum value of type WakeLockType.",
                "TypeError: Illegal invocation",
                "denied",
            ]
        );
    }
}
