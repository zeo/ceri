use super::events::HostEventFields;
use super::*;

pub const LEAVE_QUESTION: &str = "Leave this page? Changes you made may not be saved.";

impl ScriptRuntime {
    // asks the page and its iframes whether they may be left; the reader decides when one of
    // them objects, once the page has been used and there is somebody to ask
    pub(crate) fn confirm_leaving(&mut self) -> bool {
        let _leaving = crate::host::interrupt::leaving();
        let _heap = heap::enter(self.heap_id);
        let requested = self.pending_navigation.take();
        // alert and the like stay silent meanwhile
        let dialogs = self.script_dialogs.take();
        let mut windows = vec![(ListenerTarget::Window, self.link.sandbox())];
        windows.extend(self.open_frames().into_iter().map(|(owner, window, _)| {
            let sandbox = self.frame_windows[&owner].link.sandbox();
            (ListenerTarget::Object(window), sandbox)
        }));
        let mut objects = false;
        for (window, sandbox) in windows {
            let event = self.host_event("beforeunload", HostEventFields::default());
            if let Err(error) = self.dispatch(&event, window) {
                self.report_exception(error);
            }
            objects |= sandbox.modals
                && (event.canceled()
                    || matches!(event.field("returnValue"), Some(Value::String(text)) if !text.is_empty()));
        }
        self.script_dialogs = dialogs;
        // where a listener tried to go instead is ignored
        self.pending_navigation = requested;
        if !objects || self.activated_at.is_none() {
            return true;
        }
        let Some(dialogs) = self.script_dialogs.clone() else {
            return true;
        };
        let document = self.document.borrow();
        let title = document.title_of(document.root()).unwrap_or_default();
        drop(document);
        dialogs.asked_by(&self.link.origin());
        dialogs.confirm_leave(&title)
    }

    // whether the page can stand still while another is shown and go on from there: nothing of
    // it plays, listens or works elsewhere. unload is no reason against it and is not sent then,
    // as in safari, since scripts that measure visits listen for it on many sites
    pub(crate) fn can_rest(&mut self) -> bool {
        let _heap = heap::enter(self.heap_id);
        self.has_loaded()
            && !self.left
            && self.workers.is_empty()
            && !self.sockets.has_connections()
            && !self.apart.iter().any(netfetch::ApartFetch::is_arriving)
            && !self
                .event_sources
                .values()
                .any(eventsource::SourceState::is_open)
            && !self.indexed_db.is_busy()
            && self.lock_queue.borrow().is_empty()
            && self.wake_locks.is_idle()
            && self.places.is_idle()
            && self.user_media.is_idle()
            && self.media_recorder.is_idle()
            && self.fullscreen_element.is_none()
            && !self.plays_on()
    }

    // the page is shown again as it was left
    pub(crate) fn return_to_page(&mut self) {
        let _heap = heap::enter(self.heap_id);
        self.left = false;
        self.rests = false;
        self.set_content_active(true);
        for world in &mut self.content_worlds {
            world.runtime.set_content_active(true);
        }
        self.pending_navigation = None;
        let mut windows = vec![(ListenerTarget::Window, self.document_node())];
        for (owner, window, root) in self.open_frames() {
            if let Some(frame) = self.frame_windows.get_mut(&owner) {
                frame.left = false;
            }
            windows.push((ListenerTarget::Object(window), root));
        }
        let visible = self.visible;
        for (window, root) in windows {
            if visible {
                self.announce(ListenerTarget::Node(root), "visibilitychange");
            }
            self.announce_transition(window, "pageshow", true);
        }
        if let Err(error) = self.drain_microtasks() {
            self.report_exception(error);
        }
    }

    // the last events of a page and its iframes, or for one that rests the last until it is
    // shown again
    pub(crate) fn leave_page(&mut self, rests: bool) {
        let _leaving = crate::host::interrupt::leaving();
        let _heap = heap::enter(self.heap_id);
        if std::mem::replace(&mut self.left, true) {
            return;
        }
        self.rests = rests;
        let dialogs = self.script_dialogs.take();
        let root = self.document_node();
        self.leave_document(ListenerTarget::Window, root);
        for (owner, ..) in self.open_frames() {
            self.leave_frame(owner);
        }
        self.script_dialogs = dialogs;
        if rests {
            self.set_content_active(false);
            for world in &mut self.content_worlds {
                world.runtime.set_content_active(false);
            }
            self.hold_media();
        }
    }

    // whether another page waits for this one to close a database
    pub(crate) fn is_waited_for(&self) -> bool {
        self.indexed_db.is_asked_to_close() || self.is_wanted_by_others()
    }

    // whether the page was told that it may be shown again
    pub(crate) fn rests(&self) -> bool {
        self.rests
    }

    // the last events of an iframe's document that is replaced or goes with its element
    pub(super) fn leave_frame(&mut self, owner: NodeId) {
        let Some(frame) = self.frame_windows.get_mut(&owner) else {
            return;
        };
        if let Some(document) = &frame.document
            && !std::mem::replace(&mut frame.left, true)
        {
            let (window, root) = (ListenerTarget::Object(frame.target), document.id);
            if let Err(error) = self.set_frame_readiness(owner, "complete") {
                self.report_exception(error);
            }
            self.leave_document(window, root);
            if let Some(realm) = self.frame_windows.get(&owner).and_then(|frame| frame.realm) {
                self.forget_workers_of(realm);
            }
        }
    }

    // the iframes in a subtree that is about to be taken out
    pub(super) fn leave_frames_in(&mut self, node: NodeId) {
        let mut leaving = self.open_frames();
        {
            let document = self.document.borrow();
            leaving.retain(|&(owner, ..)| {
                std::iter::successors(Some(owner), |&at| document.composed_parent(at))
                    .any(|at| at == node)
            });
        }
        for (owner, ..) in leaving {
            self.leave_frame(owner);
        }
    }

    fn leave_document(&mut self, window: ListenerTarget, root: NodeId) {
        let rests = self.rests;
        self.announce_transition(window, "pagehide", rests);
        // the document is hidden while it hears of it, the others hear in their turn
        let visible = std::mem::replace(&mut self.visible, false);
        if visible {
            self.announce(ListenerTarget::Node(root), "visibilitychange");
        }
        if !rests {
            self.announce(window, "unload");
        }
        self.visible = visible;
    }

    // tells every open document that the window was shown or hidden
    pub(super) fn announce_visibility(&mut self) {
        let mut roots = vec![self.document_node()];
        roots.extend(self.open_frames().into_iter().map(|(.., root)| root));
        for root in roots {
            self.announce(ListenerTarget::Node(root), "visibilitychange");
        }
    }

    fn announce(&mut self, target: ListenerTarget, event_type: &str) {
        if let Err(error) = self.fire(target, event_type, HostEventFields::default()) {
            self.report_exception(error);
        }
    }

    fn announce_transition(&mut self, target: ListenerTarget, event_type: &str, persisted: bool) {
        let event = self.host_event(event_type, HostEventFields::default());
        if persisted {
            event.set_field("persisted", Value::Bool(true));
        }
        if let Err(error) = self.dispatch(&event, target) {
            self.report_exception(error);
        }
    }

    // each iframe with a document, its window and that document, in the order they were made
    pub(super) fn open_frames(&self) -> Vec<(NodeId, u32, NodeId)> {
        let document = self.document.borrow();
        let mut frames: Vec<_> = self
            .frame_windows
            .iter()
            .filter(|(owner, _)| document.frame_hosts.contains(owner))
            .filter_map(|(&owner, frame)| Some((owner, frame.target, frame.document.as_ref()?.id)))
            .collect();
        frames.sort_unstable_by_key(|&(owner, ..)| owner);
        frames
    }
}
