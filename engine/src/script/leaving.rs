use super::events::HostEventFields;
use super::*;

const LEAVE_QUESTION: &str = "Leave this page? Changes you made may not be saved.";

impl ScriptRuntime {
    // asks the page and its iframes whether they may be left; the reader decides when one of
    // them objects, once the page has been used and there is somebody to ask
    pub(crate) fn confirm_leaving(&mut self) -> bool {
        let _heap = heap::enter(self.heap_id);
        let requested = self.pending_navigation.take();
        // alert and the like stay silent meanwhile
        let dialogs = self.script_dialogs.take();
        let mut windows = vec![ListenerTarget::Window];
        windows.extend(
            self.open_frames()
                .into_iter()
                .map(|(_, window, _)| ListenerTarget::Object(window)),
        );
        let mut objects = false;
        for window in windows {
            let event = self.host_event("beforeunload", HostEventFields::default());
            if let Err(error) = self.dispatch(&event, window) {
                self.report_exception(error);
            }
            objects |= event.canceled()
                || matches!(event.field("returnValue"), Some(Value::String(text)) if !text.is_empty());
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
        dialogs.confirm(&title, LEAVE_QUESTION)
    }

    // the last events of a page and its iframes
    pub(crate) fn leave_page(&mut self) {
        let _heap = heap::enter(self.heap_id);
        if std::mem::replace(&mut self.left, true) {
            return;
        }
        let dialogs = self.script_dialogs.take();
        let root = self.document_node();
        self.leave_document(ListenerTarget::Window, root);
        for (owner, ..) in self.open_frames() {
            self.leave_frame(owner);
        }
        self.script_dialogs = dialogs;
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
            self.leave_document(window, root);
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
        self.announce(window, "pagehide");
        // the document is hidden while it hears of it, the others hear in their turn
        let visible = std::mem::replace(&mut self.visible, false);
        if visible {
            self.announce(ListenerTarget::Node(root), "visibilitychange");
        }
        self.announce(window, "unload");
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

    // each iframe with a document, its window and that document, in the order they were made
    fn open_frames(&self) -> Vec<(NodeId, u32, NodeId)> {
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
