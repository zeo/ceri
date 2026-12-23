use super::*;

const LONGEST: usize = 4096;

// where a document says it was opened from, and what its server lets the next ones know
#[derive(Default)]
pub(super) struct Referrer {
    pub(super) text: String,
    policy: &'static str,
}

impl Referrer {
    pub(super) fn new(text: String, header: Option<&str>) -> Self {
        let policy = header.and_then(|header| header.split(',').rev().find_map(named));
        Self {
            text,
            policy: policy.unwrap_or_default(),
        }
    }
}

impl HistoryState {
    pub(crate) fn referrer(&self) -> &str {
        &self.referrer
    }

    pub(crate) fn set_referrer(&mut self, referrer: String) {
        self.referrer = referrer;
    }

    // a server that sends the reader on to another origin shows it no more than the default
    pub(crate) fn redirect_referrer(&mut self, to: &AppUrl) {
        let from = crate::weburl::Url::parse(&self.referrer, None);
        if let Some(from) = from.filter(|from| from.origin() != to.origin()) {
            self.referrer = if from.scheme() == "https" && to.scheme() == "http" {
                String::new()
            } else {
                format!("{}/", from.origin())
            };
        }
    }
}

fn named(policy: &str) -> Option<&'static str> {
    let policy = policy.trim();
    cors::REFERRER_POLICIES
        .iter()
        .find(|known| !known.is_empty() && known.eq_ignore_ascii_case(policy))
        .copied()
}

fn named_by_meta(policy: &str) -> Option<&'static str> {
    named(policy).or_else(|| match policy.trim().to_ascii_lowercase().as_str() {
        "never" => Some("no-referrer"),
        "default" => Some("strict-origin-when-cross-origin"),
        "always" => Some("unsafe-url"),
        "origin-when-crossorigin" => Some("origin-when-cross-origin"),
        _ => None,
    })
}

fn without_fragment(url: &AppUrl) -> String {
    url.with_query_fragment(url.query(), "").to_string()
}

// what a policy tells the document at to, or a srcdoc or blank one, of the one at from
fn told(policy: &str, from: &AppUrl, to: Option<&AppUrl>) -> String {
    let same = to.is_some_and(|to| to.origin() == from.origin());
    let downgrade = from.scheme() == "https" && to.is_some_and(|to| to.scheme() == "http");
    let origin = || format!("{}/", from.origin());
    let whole = || Some(without_fragment(from)).filter(|url| url.len() <= LONGEST);
    match policy {
        "no-referrer" => String::new(),
        "same-origin" if !same => String::new(),
        "origin" => origin(),
        "no-referrer-when-downgrade" | "strict-origin" if downgrade => String::new(),
        "strict-origin" => origin(),
        "unsafe-url" | "no-referrer-when-downgrade" => whole().unwrap_or_else(origin),
        _ if same => whole().unwrap_or_else(origin),
        "origin-when-cross-origin" => origin(),
        _ if downgrade => String::new(),
        _ => origin(),
    }
}

impl ScriptRuntime {
    pub(crate) fn set_referrer(&mut self, referrer: &str, policy: Option<&str>) {
        self.referrer = Referrer::new(referrer.to_string(), policy);
    }

    // what document.referrer reads in the document at a root
    pub(super) fn referrer_text(&self, root: NodeId) -> String {
        if root == self.document_node() {
            return self.referrer.text.clone();
        }
        self.frame_owner(root)
            .map(|owner| self.frame_windows[&owner].referrer.text.clone())
            .unwrap_or_default()
    }

    // what the document at a url learns of the one that leads to it, through the link, form or
    // iframe at source or else through the running script
    pub(super) fn referrer_to(&self, source: Option<NodeId>, to: Option<&AppUrl>) -> String {
        let frame = match source {
            Some(node) => self.frame_around(node),
            None => self.script_frame(),
        };
        let mut policy = None;
        if let Some(node) = source {
            let document = self.document.borrow();
            if let Some(element) = document
                .element(node)
                .filter(|element| matches!(&*element.name, "a" | "area" | "iframe"))
            {
                if element.name != "iframe"
                    && element
                        .attr("rel")
                        .unwrap_or_default()
                        .split_ascii_whitespace()
                        .any(|word| word.eq_ignore_ascii_case("noreferrer"))
                {
                    return String::new();
                }
                policy = element.attr("referrerpolicy").and_then(named);
            }
        }
        self.referrer_from(frame, policy, to)
    }

    pub(crate) fn referrer_from(
        &self,
        frame: Option<NodeId>,
        policy: Option<&'static str>,
        to: Option<&AppUrl>,
    ) -> String {
        let shown = frame.and_then(|owner| self.frame_windows.get(&owner));
        // a srcdoc or blank document goes by the address and policy of the page
        let page = shown.and_then(|frame| frame.page_location());
        let own = match (page, shown) {
            (Some(_), Some(frame)) => &frame.referrer,
            _ => &self.referrer,
        };
        let policy = policy
            .or_else(|| {
                let document = self.document.borrow();
                let root = shown
                    .and_then(|frame| frame.document.as_ref())
                    .map_or_else(|| document.root(), |handle| handle.id);
                document
                    .descendants(root)
                    .filter_map(|node| document.element(node))
                    .filter(|element| {
                        element.name == "meta"
                            && element
                                .attr("name")
                                .is_some_and(|name| name.eq_ignore_ascii_case("referrer"))
                    })
                    .filter_map(|element| named_by_meta(element.attr("content")?))
                    .last()
            })
            .unwrap_or(own.policy);
        told(policy, &page.unwrap_or(&self.location).borrow(), to)
    }

    // the blank document an iframe starts with learns the address whatever the policy
    pub(super) fn blank_referrer(&self) -> String {
        without_fragment(&self.location.borrow())
    }
}
