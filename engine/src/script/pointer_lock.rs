use super::*;

#[derive(Debug, Default)]
pub(super) struct PointerLock {
    // whether the host can hold the pointer in place for the page
    allowed: bool,
    element: Option<NodeId>,
    // a page that let go of the pointer itself may take it again without a new gesture
    left_by_page: bool,
}

impl ScriptRuntime {
    pub(crate) fn allow_pointer_lock(&mut self, allowed: bool) {
        self.pointer_lock.allowed = allowed;
    }

    pub(crate) fn pointer_lock_element(&self) -> Option<NodeId> {
        self.pointer_lock.element
    }

    pub(super) fn request_pointer_lock(&mut self, node: NodeId) -> Value {
        let promise = Self::pending_promise();
        let active = self.transiently_active();
        // the element rides along so that it outlives the wait
        let arguments = vec![Value::Promise(promise.clone()), self.node_value(node)];
        self.schedule_callback(
            Value::builtin(Builtin::native(Native::LockPointer(node, active))),
            arguments,
        );
        Value::Promise(promise)
    }

    pub(super) fn lock_pointer(
        &mut self,
        node: NodeId,
        active: bool,
        promise: &PromiseHandle,
    ) -> Result<(), ScriptError> {
        let refusal = if !self.document.borrow().is_connected(node) {
            Some((
                "WrongDocumentError",
                "Failed to execute 'requestPointerLock' on 'Element': Target Element removed from DOM",
            ))
        } else if !self.sandbox_around(node).pointer_lock {
            Some((
                "SecurityError",
                "Blocked pointer lock on an element because the element's frame is sandboxed and the 'allow-pointer-lock' permission is not set.",
            ))
        } else if !self.pointer_lock.allowed || !self.visible {
            Some((
                "WrongDocumentError",
                "The root document of this element is not valid for pointer lock.",
            ))
        } else if !active && !self.pointer_lock.left_by_page && self.pointer_lock.element.is_none()
        {
            Some((
                "NotAllowedError",
                "A user gesture is required to request Pointer Lock.",
            ))
        } else {
            None
        };
        let event = if let Some((name, message)) = refusal {
            let reason = dom_exception(name, message);
            self.settle_promise(promise, PromiseOutcome::Rejected(reason));
            "pointerlockerror"
        } else {
            self.pointer_lock.element = Some(node);
            self.release_pointer_capture()?;
            self.settle_promise(promise, PromiseOutcome::Fulfilled(Value::Undefined));
            "pointerlockchange"
        };
        self.drain_microtasks()?;
        self.fire_pointer_lock(event)
    }

    // lets go of the pointer, whether the page asked or the user or the host did
    pub(crate) fn leave_pointer_lock(&mut self, by_page: bool) -> Result<bool, ScriptError> {
        let _heap = heap::enter(self.heap_id);
        if self.pointer_lock.element.take().is_none() {
            return Ok(false);
        }
        self.pointer_lock.left_by_page = by_page;
        if !by_page {
            self.activated_at = None;
        }
        self.fire_pointer_lock("pointerlockchange")?;
        Ok(true)
    }

    fn fire_pointer_lock(&mut self, event: &str) -> Result<(), ScriptError> {
        let document = ListenerTarget::Node(self.document_node());
        self.fire(document, event, HostEventFields::default())?;
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::dom::Document;

    const PAGE: &str = "<div id=a><p id=b></p></div><div id=h></div>";
    const WATCH: &str = r#"
        const root = h.attachShadow({mode: 'open'});
        root.innerHTML = '<i></i>';
        const inner = root.querySelector('i');
        const name = () => document.pointerLockElement ? document.pointerLockElement.id : null;
        for (const type of ['pointerlockchange', 'pointerlockerror']) {
            document['on' + type] = event =>
                console.log(event.type, name(), event.bubbles, event.cancelable);
        }
        const ask = element => { element.requestPointerLock().then(
            value => console.log('locked', value, name()),
            error => console.log(error.name, error.message)); };
    "#;

    fn page(allowed: bool) -> ScriptRuntime {
        let document = Document::parse(PAGE).expect("the page parses");
        let mut runtime = ScriptRuntime::new(Rc::new(RefCell::new(document)));
        runtime.allow_pointer_lock(allowed);
        runtime.evaluate_script(WATCH).expect("the page runs");
        runtime
    }

    fn after(runtime: &mut ScriptRuntime, source: &str) -> Vec<String> {
        let seen = runtime.logs().len();
        runtime.evaluate_script(source).expect("the script runs");
        runtime.advance_time(1).expect("the tasks run");
        runtime.logs()[seen..].to_vec()
    }

    #[test]
    fn a_pointer_lock_needs_a_host_a_gesture_and_a_connected_element() {
        let mut runtime = page(false);
        runtime.note_activation();
        assert_eq!(
            after(&mut runtime, "ask(a); console.log(name())"),
            [
                "null",
                "WrongDocumentError The root document of this element is not valid for pointer lock.",
                "pointerlockerror null false false",
            ]
        );
        let mut runtime = page(true);
        assert_eq!(
            after(&mut runtime, "ask(a)")[0],
            "NotAllowedError A user gesture is required to request Pointer Lock."
        );
        runtime.note_activation();
        assert!(
            after(&mut runtime, "ask(document.createElement('p'))")[0]
                .ends_with("Target Element removed from DOM")
        );
    }

    #[test]
    fn a_lock_moves_between_elements_and_ends_when_asked_or_when_its_element_goes() {
        let mut runtime = page(true);
        runtime.note_activation();
        assert_eq!(
            after(&mut runtime, "ask(a)"),
            ["locked undefined a", "pointerlockchange a false false"]
        );
        runtime.activated_at = None;
        assert_eq!(
            after(&mut runtime, "ask(b)")[1],
            "pointerlockchange b false false"
        );
        assert_eq!(
            after(
                &mut runtime,
                "document.exitPointerLock(); console.log(name())"
            ),
            ["b", "pointerlockchange null false false"]
        );
        // no gesture is needed after the page let go by itself
        assert_eq!(after(&mut runtime, "ask(b)")[0], "locked undefined b");
        assert_eq!(
            after(&mut runtime, "b.remove()"),
            ["pointerlockchange null false false"]
        );
        assert!(after(&mut runtime, "ask(a)")[0].starts_with("NotAllowedError"));
    }

    #[test]
    fn a_lock_in_a_shadow_tree_shows_outside_as_its_host() {
        let mut runtime = page(true);
        runtime.note_activation();
        after(&mut runtime, "ask(inner)");
        assert_eq!(
            after(
                &mut runtime,
                "console.log(name(), root.pointerLockElement === inner)"
            ),
            ["h true"]
        );
        after(&mut runtime, "ask(a)");
        assert_eq!(
            after(&mut runtime, "console.log(root.pointerLockElement)"),
            ["null"]
        );
    }

    #[test]
    fn escape_and_hiding_the_page_end_a_lock() {
        let mut runtime = page(true);
        runtime.note_activation();
        after(
            &mut runtime,
            "document.onkeydown = () => console.log('key'); ask(a)",
        );
        runtime
            .key_down_with_modifiers("Escape", KeyModifiers::default())
            .expect("the key lands");
        assert_eq!(
            runtime.logs().last().map(String::as_str),
            Some("pointerlockchange null false false")
        );
        runtime.note_activation();
        after(&mut runtime, "ask(a)");
        runtime.set_visible(false).expect("the page hides");
        assert_eq!(runtime.pointer_lock_element(), None);
    }
}
