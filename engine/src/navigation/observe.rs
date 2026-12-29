use super::{AppUrl, ContentScripts};
use serde_json::{Value, json};
use std::sync::Arc;

#[derive(Clone, Copy, PartialEq)]
enum Stage {
    Requested,
    Committed,
    Parsed,
    Completed,
    Failed,
}

pub(crate) struct Observer {
    pub(crate) provider: Arc<dyn ContentScripts>,
    frame: u64,
    parent: Option<(u64, String)>,
    pub(crate) document: String,
    url: String,
    stage: Stage,
    transition: &'static str,
}

impl Observer {
    pub(crate) fn loading_child(&self) -> Option<super::ScriptFrame> {
        if self.parent.is_none() || self.stage != Stage::Committed {
            return None;
        }
        Some(super::ScriptFrame {
            frame_id: u32::try_from(self.frame).ok()?,
            document_id: self.document.clone(),
            url: self.url.clone(),
        })
    }

    pub(crate) fn matches(&self, frame: &super::ScriptFrame) -> bool {
        self.frame == u64::from(frame.frame_id)
            && self.document == frame.document_id
            && self.url == frame.url
            && !matches!(self.stage, Stage::Requested | Stage::Failed)
    }

    pub(super) fn top(provider: &Arc<dyn ContentScripts>, url: &AppUrl) -> Option<Box<Self>> {
        provider.navigation_revision()?;
        Some(Self::start(provider, 0, None, url.to_string()))
    }

    fn start(
        provider: &Arc<dyn ContentScripts>,
        frame: u64,
        parent: Option<(u64, String)>,
        url: String,
    ) -> Box<Self> {
        let observer = Box::new(Self {
            provider: provider.clone(),
            frame,
            parent,
            document: crate::script::new_document_id(),
            url,
            stage: Stage::Requested,
            transition: "link",
        });
        observer.send("onBeforeNavigate", json!({}));
        observer
    }

    pub(crate) fn child(&self, frame: u64, url: String) -> Box<Self> {
        Self::start(
            &self.provider,
            frame,
            Some((self.frame, self.document.clone())),
            url,
        )
    }

    pub(super) fn next(&self, url: &AppUrl) -> Box<Self> {
        Self::start(
            &self.provider,
            self.frame,
            self.parent.clone(),
            url.to_string(),
        )
    }

    fn send(&self, name: &'static str, mut data: Value) {
        let Some(revision) = self.provider.navigation_revision() else {
            return;
        };
        data["url"] = json!(self.url);
        data["frameId"] = json!(self.frame);
        if let Some((parent, document)) = &self.parent {
            data["parentFrameId"] = json!(parent);
            data["parentDocumentId"] = json!(document);
        } else {
            data["parentFrameId"] = json!(-1);
        }
        if name != "onBeforeNavigate" {
            data["documentId"] = json!(self.document);
        }
        self.provider.on_navigation(revision, name, data);
    }

    pub(crate) fn commit(&mut self, url: String, transition: &'static str, history: bool) {
        let mut qualifiers = Vec::new();
        if history {
            qualifiers.push("forward_back");
        }
        if url != self.url {
            qualifiers.push("server_redirect");
        }
        self.url = url;
        self.stage = Stage::Committed;
        self.transition = if self.parent.is_some() {
            "auto_subframe"
        } else {
            transition
        };
        self.send(
            "onCommitted",
            json!({"transitionType":self.transition,"transitionQualifiers":qualifiers}),
        );
    }

    pub(crate) fn parsed(&mut self) {
        if self.stage == Stage::Committed {
            self.stage = Stage::Parsed;
            self.send("onDOMContentLoaded", json!({}));
        }
    }

    pub(crate) fn completed(&mut self) {
        if matches!(self.stage, Stage::Parsed | Stage::Committed) {
            self.stage = Stage::Completed;
            self.send("onCompleted", json!({}));
        }
    }

    pub(crate) fn fail(&mut self, error: &'static str) {
        self.stage = Stage::Failed;
        self.send("onErrorOccurred", json!({"error":error}));
    }

    pub(crate) fn history(&mut self, url: &AppUrl, back: bool) {
        let url = url.to_string();
        let fragment = self.url != url && self.url.split('#').next() == url.split('#').next();
        let event = if fragment {
            "onReferenceFragmentUpdated"
        } else {
            "onHistoryStateUpdated"
        };
        let transition = if back && !fragment {
            self.transition
        } else {
            "link"
        };
        let qualifiers: &[&str] = if back { &["forward_back"] } else { &[] };
        self.url = url;
        self.send(
            event,
            json!({"transitionType":transition,"transitionQualifiers":qualifiers}),
        );
    }

    pub(super) fn restore(&mut self) {
        self.send("onBeforeNavigate", json!({}));
        self.commit(self.url.clone(), self.transition, true);
        self.completed();
    }
}

impl Drop for Observer {
    fn drop(&mut self) {
        if !matches!(self.stage, Stage::Completed | Stage::Failed) {
            self.fail("net::ERR_ABORTED");
        }
        if self.stage == Stage::Completed {
            self.send("discard", json!({}));
        }
    }
}
