// a tab whose pages run in one process per site: a process is told what the tab went through
// when a page of its site comes to show, and hands back what it kept when another one's does

use super::{
    AppUrl, Browser, HistoryCommit, HistoryStep, NavigationError, NavigationStatus,
    ResourceRequest, WindowLine,
};
use crate::script::{HistoryState, StorageData};
use std::cell::RefCell;
use std::collections::BTreeMap;
use std::rc::Rc;

// stands in the history for a page of another site, of which this process learns only that it
// is there
const HOLE: &str = "https://elsewhere.ceri.invalid/";
// how much of a tab's sessionStorage goes from one process to the next
const MAX_SESSION_BYTES: usize = 32 * 1024 * 1024;

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct HistoryEntry {
    pub url: String,
    pub document: u64,
    // only for the processes of the page's own site; none for what this one still has itself
    pub state: Option<Vec<u8>>,
}

// a page that comes to show in a tab after one of another process
pub struct Entrance {
    pub url: String,
    pub method: String,
    pub step: HistoryStep,
    pub referrer: String,
    // the history of the tab, with none for the pages of other sites, and where it stood
    pub entries: Vec<Option<HistoryEntry>>,
    pub index: Option<usize>,
    // the window's name, unless it keeps the one it had here
    pub name: Option<String>,
    // whether a page opened the tab, and the line to it while that is there
    pub by_script: bool,
    pub opener: Option<WindowLine>,
    // the windows that the pages before opened
    pub opened: Vec<(String, WindowLine)>,
    pub session: Vec<(String, Vec<u8>)>,
    // the tab shows a page of this process as it is, so nothing but the address is news
    pub goes_on: bool,
}

// what a process hands back when a page of another site comes to show
#[derive(Clone, Debug, Default, PartialEq)]
pub struct Departure {
    pub entries: Vec<(usize, HistoryEntry)>,
    pub name: String,
    pub scroll: (f32, f32),
    pub session: Vec<(String, Vec<u8>)>,
    // whether a page rests here that can be shown again as it was
    pub rests: bool,
}

// where the tab stands in its history, and the entries that changed
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct HistoryPlace {
    pub index: usize,
    pub length: usize,
    pub changed: Vec<(usize, String)>,
}

fn hole() -> AppUrl {
    AppUrl::parse_web(HOLE).expect("a fixed address")
}

pub(super) fn is_hole(url: &AppUrl) -> bool {
    url.origin() == HOLE.trim_end_matches('/')
}

impl Browser {
    // shows a page after one that another process showed in the same tab
    pub fn enter(&mut self, entrance: Entrance) -> Result<NavigationStatus, NavigationError> {
        let url = self.address(&entrance.url)?;
        if !entrance.goes_on {
            self.take_history(entrance.entries, entrance.index);
            self.take_windows(
                entrance.name,
                entrance.by_script,
                entrance.opener,
                entrance.opened,
            );
        }
        for (key, values) in entrance.session {
            if let Ok(storage) = StorageData::with_values(&values) {
                (self.web_session_storages.borrow_mut())
                    .insert(key, Rc::new(RefCell::new(storage)));
            }
        }
        let commit = match entrance.step {
            HistoryStep::To(index) if index < self.history.len() => {
                let state = self.history_states[index].clone();
                if let Some(shown) = self.return_to_kept_page(index, &state)? {
                    return Ok(shown);
                }
                HistoryCommit::Traverse { index, state }
            }
            step => {
                let mut state = HistoryState::default();
                state.set_referrer(entrance.referrer);
                match step {
                    HistoryStep::Replace => HistoryCommit::Replace { state },
                    _ => HistoryCommit::Push { state },
                }
            }
        };
        let request = ResourceRequest::new(url, entrance.method, BTreeMap::new(), Vec::new())?;
        self.entering = true;
        let status = self.navigate_request(request.with_top_level(true), commit, 0);
        self.entering = false;
        status
    }

    // tells the page that it is left for one in another process
    pub fn depart(&mut self) -> Departure {
        let around = self.take_surroundings();
        self.leave_page_for_another(&around);
        if let Err(error) = self.persist_storage() {
            eprintln!("ceri: the page's storage was not saved: {error}");
        }
        let scroll = self.document_scroll_offset();
        let entries = (0..self.history.len())
            .filter(|&at| !is_hole(&self.history[at]))
            .map(|at| {
                let entry = HistoryEntry {
                    url: self.history[at].to_string(),
                    document: self.history_document_ids[at],
                    state: Some(self.history_states[at].to_bytes()),
                };
                (at, entry)
            })
            .collect();
        let mut room = MAX_SESSION_BYTES;
        let session = (self.web_session_storages.borrow().iter())
            .filter_map(|(key, storage)| Some((key.clone(), storage.borrow().values_to_bytes()?)))
            .filter(|(_, values)| {
                let fits = values.len() <= room;
                room -= if fits { values.len() } else { 0 };
                fits
            })
            .collect();
        self.put_page_away(around);
        self.current_url = None;
        self.current_document_id = None;
        self.history_index = None;
        self.last_navigation_failure = None;
        self.forget_pointer();
        Departure {
            entries,
            name: self.leave_windows(),
            scroll,
            session,
            rests: !self.kept.is_empty(),
        }
    }

    fn take_history(&mut self, entries: Vec<Option<HistoryEntry>>, index: Option<usize>) {
        let had = std::mem::take(&mut self.history);
        let had_states = std::mem::take(&mut self.history_states);
        self.history_document_ids.clear();
        self.history_index = index.filter(|index| *index < entries.len());
        for (at, entry) in entries.into_iter().enumerate() {
            let parsed = entry.and_then(|entry| Some((self.address(&entry.url).ok()?, entry)));
            let Some((url, entry)) = parsed else {
                self.history.push(hole());
                self.history_states.push(HistoryState::default());
                self.history_document_ids.push(0);
                continue;
            };
            let state = match entry.state {
                Some(state) => HistoryState::from_bytes(&state).ok(),
                None => had_states
                    .get(at)
                    .filter(|_| had.get(at) == Some(&url))
                    .cloned(),
            };
            self.history.push(url);
            self.history_states.push(state.unwrap_or_default());
            self.history_document_ids.push(entry.document);
            // a document that comes now is none of those that were there
            self.next_document_id = self.next_document_id.max(entry.document.saturating_add(1));
        }
    }

    // where the tab stands, when that is news
    pub(crate) fn history_place(&mut self) -> HistoryPlace {
        let changed = std::mem::take(&mut self.history_changed);
        HistoryPlace {
            index: self.history_index.unwrap_or_default(),
            length: self.history.len(),
            changed: (changed.into_iter())
                .filter_map(|at| Some((at, self.history.get(at)?.to_string())))
                .collect(),
        }
    }

    pub(crate) fn has_moved(&self) -> bool {
        !self.history_changed.is_empty()
    }
}

#[cfg(test)]
mod tests {
    use super::super::{
        Landed, LinkOpener, Resource, ResourceBundle, ResourceProvider, ResourceResponse,
    };
    use super::*;
    use std::cell::Cell;

    // the host of two sites, of whose pages this process gets only those of the shop
    #[derive(Default)]
    struct Host {
        asked: RefCell<Vec<(String, HistoryStep, u64)>>,
        away: RefCell<Vec<(String, HistoryStep, u64)>>,
        steps: RefCell<Vec<usize>>,
        // the next page is one that redirects from the shop led to
        lands: Cell<Option<&'static str>>,
    }

    impl ResourceProvider for Host {
        fn provide(&self, _: &AppUrl) -> Result<Option<Resource>, NavigationError> {
            Ok(None)
        }

        fn takes_over(&self, request: &ResourceRequest) -> bool {
            let away = request.url().host() != "shop.test";
            if away {
                let url = request.url().to_string();
                let asked = (url, request.step(), request.frame_context());
                self.away.borrow_mut().push(asked);
            }
            away
        }

        fn provide_response(
            &self,
            request: &ResourceRequest,
        ) -> Result<Option<ResourceResponse>, NavigationError> {
            let url = request.url().to_string();
            let mut asked = self.asked.borrow_mut();
            asked.push((url.clone(), request.step(), request.frame_context()));
            if request.url().path() == "/leads-away" {
                return Err(NavigationError::Elsewhere);
            }
            let page = format!(
                "<title>{url}</title><p>{}</p><img src=/dot.png>",
                request.headers().get("referer").map_or("", String::as_str)
            );
            let page = ResourceResponse::new(200, "text/html", BTreeMap::new(), page.into_bytes())?
                .with_frame_context(asked.len() as u64);
            Ok(Some(match self.lands.take() {
                Some(url) => page.landing_at(Landed {
                    url: AppUrl::parse_web(url)?,
                    redirects: 2,
                    crossed_origins: true,
                }),
                None => page,
            }))
        }
    }

    impl LinkOpener for Host {
        fn open(&self, _: &str) {}

        fn step_to(&self, index: usize) {
            self.steps.borrow_mut().push(index);
        }
    }

    fn browser() -> (Browser, Rc<Host>) {
        let host = Rc::new(Host::default());
        let browser = Browser::with_resource_provider(ResourceBundle::default(), host.clone())
            .with_web_mode(true)
            .with_link_opener(host.clone());
        (browser, host)
    }

    fn entrance(url: &str, step: HistoryStep) -> Entrance {
        Entrance {
            url: url.into(),
            method: "GET".into(),
            step,
            referrer: String::new(),
            entries: Vec::new(),
            index: None,
            name: None,
            by_script: false,
            opener: None,
            opened: Vec::new(),
            session: Vec::new(),
            goes_on: false,
        }
    }

    // a page asks for its pictures and has loaded once time goes on
    fn open(browser: &mut Browser, url: &str) {
        browser.navigate(url).unwrap();
        for _ in 0..4 {
            browser.advance_time(0).unwrap();
        }
    }

    fn read(browser: &mut Browser, source: &str) -> String {
        browser.evaluate_script(source).expect("a script")
    }

    const HOME: &str = "https://shop.test/";

    #[test]
    fn a_link_to_another_site_leaves_the_page_running() {
        let (mut browser, host) = browser();
        browser.navigate(HOME).unwrap();
        for (source, step) in [
            ("location.href = 'https://pay.test/'", HistoryStep::Push),
            (
                "location.replace('https://pay.test/')",
                HistoryStep::Replace,
            ),
        ] {
            read(&mut browser, source);
            browser.pump().unwrap();
            let asked = host.away.borrow_mut().pop().expect("the host is asked");
            // by the page the host gave a number
            assert_eq!(asked, ("https://pay.test/".into(), step, 1));
        }
        assert!(
            host.asked
                .borrow()
                .iter()
                .all(|(url, ..)| url.starts_with(HOME))
        );
        read(&mut browser, "location.href = '/leads-away'");
        browser.pump().unwrap();
        assert_eq!(
            read(&mut browser, "location.href + history.length"),
            format!("{HOME}1")
        );
    }

    #[test]
    fn requests_name_the_document_they_came_from() {
        let (mut browser, host) = browser();
        open(&mut browser, HOME);
        open(&mut browser, "https://shop.test/next");
        let asked = host.asked.borrow();
        let of = |url: &str| -> Vec<u64> {
            let asked = asked.iter().filter(|(it, ..)| it == url);
            asked.map(|(.., document)| *document).collect()
        };
        assert_eq!(of(HOME), [0]);
        assert_eq!(of("https://shop.test/next"), [1]);
        let next = asked
            .iter()
            .position(|(url, ..)| url.ends_with("next"))
            .unwrap() as u64
            + 1;
        assert_eq!(of("https://shop.test/dot.png"), [1, next]);
    }

    #[test]
    fn a_page_goes_by_the_address_the_host_followed_redirects_to() {
        let (mut browser, host) = browser();
        host.lands.set(Some("https://shop.test/landed"));
        browser.navigate("https://shop.test/go").unwrap();
        assert_eq!(
            read(&mut browser, "location.href"),
            "https://shop.test/landed"
        );
        // another origin had a part in them, so the page is not told of them
        let redirects = "performance.getEntriesByType('navigation')[0].redirectCount";
        assert_eq!(read(&mut browser, redirects), "0");
    }

    #[test]
    fn a_tab_keeps_its_history_over_the_processes_of_its_sites() {
        let (mut first, _) = browser();
        open(&mut first, HOME);
        read(
            &mut first,
            "history.pushState({ step: 2 }, '', '/two'); sessionStorage.cart = 'full'",
        );
        first.pump().unwrap();
        read(&mut first, "window.name = 'shop'; window.kept = 1");
        let place = first.history_place();
        assert_eq!((place.index, place.length, place.changed.len()), (1, 2, 2));
        assert!(!first.has_moved());
        let left = first.depart();
        assert_eq!(left.name, "shop");
        assert_eq!(left.entries.len(), 2);
        assert!(left.rests && first.current_url().is_none());

        // the page of the other site is a gap to the shop
        let mut entries: Vec<_> = left
            .entries
            .iter()
            .map(|(_, entry)| Some(entry.clone()))
            .collect();
        entries.push(None);
        let back = Entrance {
            entries: entries.clone(),
            index: Some(2),
            ..entrance("https://shop.test/two", HistoryStep::To(1))
        };
        first.enter(back).unwrap();
        // the process that has the page still shows it as it was
        assert_eq!(
            read(
                &mut first,
                "[window.kept, history.state.step, history.length].join()"
            ),
            "1,2,3"
        );

        // and another one of the site gets there with what the first one left
        let (mut second, host) = browser();
        let back = Entrance {
            entries,
            index: Some(2),
            session: left.session,
            name: Some(left.name),
            ..entrance("https://shop.test/two", HistoryStep::To(1))
        };
        second.enter(back).unwrap();
        let seen = "[history.state.step, sessionStorage.cart, name, history.length, navigation.entries().length].join()";
        assert_eq!(read(&mut second, seen), "2,full,shop,3,2");
        assert!(second.can_go_back() && second.can_go_forward());
        // the way on leads to the other site, which the host shows
        assert!(!second.forward().unwrap() || host.steps.borrow().len() == 1);
        assert_eq!(*host.steps.borrow(), [2]);
        assert_eq!(read(&mut second, "location.pathname"), "/two");
    }

    #[test]
    fn a_window_keeps_its_name_from_page_to_page() {
        let (mut browser, _) = browser();
        browser.navigate(HOME).unwrap();
        let named = "var name = 5; typeof name + name + window.name";
        assert_eq!(read(&mut browser, named), "string55");
        browser.navigate("https://shop.test/next").unwrap();
        assert_eq!(read(&mut browser, "name"), "5");
    }

    #[test]
    fn a_page_comes_after_one_of_another_site() {
        let (mut browser, host) = browser();
        let after = Entrance {
            referrer: "https://news.test/".into(),
            entries: vec![None],
            index: Some(0),
            ..entrance("https://shop.test/offer", HistoryStep::Push)
        };
        browser.enter(after).unwrap();
        // the host asked for this one to show here, so it is not asked whether it may
        assert!(host.away.borrow().is_empty());
        let seen = "[document.referrer, history.length, navigation.entries().length].join()";
        assert_eq!(read(&mut browser, seen), "https://news.test/,2,1");
        assert!(browser.can_go_back());
        read(&mut browser, "history.back()");
        browser.pump().unwrap();
        assert_eq!(*host.steps.borrow(), [0]);
    }
}
