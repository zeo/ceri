// windows a page opens and stays in touch with. another browser runs each, in this process or in
// another, and the host carries what the two say to each other along a line

use super::{AppUrl, Browser, NavigationError};
use crate::bridge::Waker;
use crate::layout::Size;
use crate::script::remote::WindowLink;
use crate::script::window_pairs::{FarSide, OpenedWindow, OpenerPolicy};
use std::collections::VecDeque;
use std::rc::Rc;
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};

// a window a page asks for with window.open
#[derive(Clone, Debug, PartialEq)]
pub struct WindowRequest {
    // a web address, or about:blank for one that is sent on later
    pub url: String,
    pub name: String,
    // whether it asked for a small window of its own over a tab
    pub popup: bool,
    pub size: Option<Size>,
    // where on the screen
    pub at: Option<(f32, f32)>,
}

// where a link opens that does not go on in its own window
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum OpenIn {
    Tab,
    BackgroundTab,
    Window,
    // a small one, as window.open asks for by its size
    Popup {
        size: Option<Size>,
        at: Option<(f32, f32)>,
    },
}

#[derive(Default)]
struct End {
    arrived: VecDeque<Vec<u8>>,
    waker: Option<Waker>,
    closed: bool,
}

// one end of a line between two windows. the host gives it to the browser that shows the other
// window, or passes packets on for one that lives in another process
pub struct WindowLine {
    ends: Arc<[Mutex<End>; 2]>,
    side: usize,
}

impl WindowLine {
    pub fn pair() -> [Self; 2] {
        let ends = Arc::new([Mutex::default(), Mutex::default()]);
        [0, 1].map(|side| Self {
            ends: ends.clone(),
            side,
        })
    }

    fn end(&self, side: usize) -> MutexGuard<'_, End> {
        self.ends[side]
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
    }

    fn tell_other(&self, change: impl FnOnce(&mut End)) {
        let waker = {
            let mut other = self.end(1 - self.side);
            change(&mut other);
            other.waker.clone()
        };
        if let Some(waker) = waker {
            waker();
        }
    }

    // called from any thread when something arrives or the other end hangs up
    pub fn set_waker(&self, waker: Waker) {
        let waiting = {
            let mut own = self.end(self.side);
            own.waker = Some(waker.clone());
            !own.arrived.is_empty() || own.closed
        };
        if waiting {
            waker();
        }
    }

    pub fn send(&self, packet: Vec<u8>) {
        self.tell_other(|other| other.arrived.push_back(packet));
    }

    pub fn take(&self) -> Vec<Vec<u8>> {
        self.end(self.side).arrived.drain(..).collect()
    }

    // whether the other end hung up; what it sent before that may still wait here
    pub fn is_closed(&self) -> bool {
        self.end(self.side).closed
    }
}

impl Drop for WindowLine {
    fn drop(&mut self) {
        self.tell_other(|other| other.closed = true);
    }
}

struct Pair {
    line: WindowLine,
    far: Rc<FarSide>,
    ours: Rc<WindowLink>,
    // whether the window over there is the one that was opened
    opened: bool,
    told: Vec<u8>,
}

impl Pair {
    fn may_stay(&self, policy: OpenerPolicy) -> bool {
        // nothing to judge by before the other side has said what it shows
        if self.far.window.page().is_none() {
            return true;
        }
        let same_origin = self.far.window.top().origin() == self.ours.top().origin();
        match self.opened {
            true => policy.keeps(self.far.policy.get(), same_origin),
            false => self.far.policy.get().keeps(policy, same_origin),
        }
    }

    fn part(&self) {
        self.far.close();
        if !self.opened {
            self.ours.forget_opener();
        }
    }
}

#[derive(Default)]
pub(super) struct Windows {
    // this browser's window, which outlasts the pages in it
    pub(super) link: Rc<WindowLink>,
    pairs: Vec<Pair>,
    policy: OpenerPolicy,
    by_script: bool,
    closing: bool,
}

impl Browser {
    // makes this the window that a page elsewhere opened by the name, at the other end of the line
    pub fn with_opener(mut self, name: &str, line: WindowLine) -> Self {
        let far = FarSide::new("", None);
        let ours = self.windows.link.clone();
        ours.open_from(name, far.window.clone());
        self.windows.by_script = true;
        self.windows.pairs.push(Pair {
            line,
            far,
            ours,
            opened: false,
            told: Vec::new(),
        });
        self
    }

    // takes up the lines that a page in another process had to other windows
    pub(super) fn take_windows(
        &mut self,
        name: Option<String>,
        by_script: bool,
        opener: Option<WindowLine>,
        opened: Vec<(String, WindowLine)>,
    ) {
        let ours = self.windows.link.clone();
        self.windows.by_script = by_script;
        ours.forget_opener();
        if let Some(name) = name {
            ours.rename(name);
        }
        if let Some(line) = opener {
            let far = FarSide::new("", None);
            ours.open_from(&ours.name(), far.window.clone());
            self.windows.pairs.push(Pair {
                line,
                far,
                ours: ours.clone(),
                opened: false,
                told: Vec::new(),
            });
        }
        for (name, line) in opened {
            self.windows.pairs.push(Pair {
                line,
                far: FarSide::new(&name, Some(ours.clone())),
                ours: ours.clone(),
                opened: true,
                told: Vec::new(),
            });
        }
        self.wake_windows();
    }

    // the host carries the lines on to the next process, so nobody is told that they end here
    pub(super) fn leave_windows(&mut self) -> String {
        self.windows.pairs.clear();
        self.windows.closing = false;
        self.windows.link.renew(None);
        self.windows.link.name()
    }

    // lets go of windows that the policy of the page about to show keeps out of its reach
    pub(super) fn meet_opener_policy(
        &mut self,
        url: &AppUrl,
        header: Option<&str>,
        embedded: bool,
    ) {
        if self.embedding.is_some() {
            return;
        }
        let header = header.filter(|_| url.potentially_trustworthy());
        self.show_to_windows(url, OpenerPolicy::parse(header, embedded));
    }

    pub(super) fn opener_policy(&self) -> OpenerPolicy {
        self.windows.policy
    }

    pub(super) fn show_to_windows(&mut self, url: &AppUrl, policy: OpenerPolicy) {
        self.windows.policy = policy;
        self.windows.link.renew(Some(url));
        self.windows.closing |= self.hear_windows();
    }

    pub(super) fn has_windows(&self) -> bool {
        !self.windows.pairs.is_empty()
    }

    // takes what the windows on other lines sent, and answers whether one asks this to close
    fn hear_windows(&mut self) -> bool {
        let mut asked = false;
        let policy = self.windows.policy;
        let mut pairs = std::mem::take(&mut self.windows.pairs);
        pairs.retain(|pair| {
            let closed = pair.line.is_closed();
            for packet in pair.line.take() {
                asked |= pair.far.receive(&packet, &pair.ours).unwrap_or_default() && !pair.opened;
            }
            let stays = !closed && pair.may_stay(policy);
            if !stays {
                pair.part();
            }
            stays
        });
        self.windows.pairs = pairs;
        asked
    }

    // opens the windows the page asked for, and says and hears what is new on every line
    pub(super) fn settle_windows(&mut self) -> Result<(), NavigationError> {
        let Some(page) = self.page.as_mut() else {
            return Ok(());
        };
        let opened = page.runtime.take_opened_windows();
        self.windows.closing |= page.runtime.take_close_request();
        for OpenedWindow {
            far,
            from,
            request,
            document,
        } in opened
        {
            let Some(opener) = &self.link_opener else {
                far.close();
                continue;
            };
            let [near, other] = WindowLine::pair();
            let mut pair = Pair {
                line: near,
                far,
                ours: from,
                opened: true,
                told: Vec::new(),
            };
            pair.tell(self.windows.policy);
            opener.open_window_from(document.as_deref(), &request, other);
            if let Some(waker) = &self.waker {
                pair.line.set_waker(waker.clone());
            }
            self.windows.pairs.push(pair);
        }
        for pair in &mut self.windows.pairs {
            pair.tell(self.windows.policy);
        }
        self.windows.closing |= self.hear_windows();
        if std::mem::take(&mut self.windows.closing)
            && (self.windows.by_script || self.extension_page.is_some())
            && let Some(opener) = &self.link_opener
        {
            opener.close_window();
        }
        Ok(())
    }

    pub(super) fn wake_windows(&self) {
        if let Some(waker) = &self.waker {
            for pair in &self.windows.pairs {
                pair.line.set_waker(waker.clone());
            }
        }
    }
}

impl Pair {
    fn tell(&mut self, policy: OpenerPolicy) {
        if let Some(state) = self.far.state(&self.ours, policy)
            && state != self.told
        {
            self.line.send(state.clone());
            self.told = state;
        }
        for packet in self.far.outgoing() {
            self.line.send(packet);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::host::{EngineHost, InputEvent, PointerButton};
    use crate::navigation::{
        LinkOpener, Resource, ResourceBundle, ResourceProvider, ResourceRequest, ResourceResponse,
    };
    use std::cell::{Cell, RefCell};
    use std::collections::BTreeMap;

    const VIEW: Size = Size {
        width: 200.0,
        height: 200.0,
    };

    type Pages = &'static [(&'static str, Option<&'static str>, &'static str)];

    struct Web(BTreeMap<&'static str, (Option<&'static str>, &'static str)>);

    impl ResourceProvider for Web {
        fn provide(&self, _: &AppUrl) -> Result<Option<Resource>, NavigationError> {
            Ok(None)
        }

        fn provide_response(
            &self,
            request: &ResourceRequest,
        ) -> Result<Option<ResourceResponse>, NavigationError> {
            let url = request.url().without_fragment();
            let Some((policy, body)) = self.0.get(url.to_string().as_str()) else {
                return Ok(None);
            };
            let headers = (policy.iter())
                .map(|policy| {
                    let name = "cross-origin-opener-policy".to_string();
                    (name, policy.to_string())
                })
                .collect();
            ResourceResponse::new(200, "text/html", headers, body.as_bytes()).map(Some)
        }
    }

    #[derive(Default)]
    struct Tabs {
        asked: RefCell<Vec<(WindowRequest, WindowLine)>>,
        plain: RefCell<Vec<String>>,
        places: RefCell<Vec<OpenIn>>,
        closed: Cell<bool>,
        wants_a_click: Cell<bool>,
    }

    impl LinkOpener for Tabs {
        fn open(&self, url: &str) {
            self.plain.borrow_mut().push(url.to_string());
        }

        fn open_from(&self, _: Option<&str>, url: &str, place: OpenIn) {
            self.places.borrow_mut().push(place);
            self.open(url);
        }

        fn opens_windows(&self) -> bool {
            true
        }

        fn wants_a_click(&self) -> bool {
            self.wants_a_click.get()
        }

        fn open_window(&self, request: &WindowRequest, line: WindowLine) {
            self.asked.borrow_mut().push((request.clone(), line));
        }

        fn close_window(&self) {
            self.closed.set(true);
        }
    }

    struct Window {
        host: EngineHost,
        tabs: Rc<Tabs>,
    }

    fn window(web: &Rc<Web>, opener: Option<(&str, WindowLine)>, url: &str) -> Window {
        window_with(Tabs::default(), web, opener, url)
    }

    fn window_with(
        tabs: Tabs,
        web: &Rc<Web>,
        opener: Option<(&str, WindowLine)>,
        url: &str,
    ) -> Window {
        let tabs = Rc::new(tabs);
        let mut browser = Browser::with_resource_provider(ResourceBundle::default(), web.clone())
            .with_web_mode(true)
            .with_link_opener(tabs.clone());
        if let Some((name, line)) = opener {
            browser = browser.with_opener(name, line);
        }
        let mut host = EngineHost::new(browser, VIEW);
        host.navigate(url).expect("page");
        Window { host, tabs }
    }

    fn web(pages: Pages) -> Rc<Web> {
        let pages = pages.iter();
        Rc::new(Web(pages
            .map(|(url, policy, body)| (*url, (*policy, *body)))
            .collect()))
    }

    // the page that opens and the one it opened, both after a while
    fn pair(pages: Pages) -> (Window, Window) {
        let web = web(pages);
        let mut page = window(&web, None, "https://page.test/");
        settle(&mut [&mut page]);
        let (request, line) = page.tabs.asked.borrow_mut().pop().expect("a window");
        let mut popup = window(&web, Some((&request.name, line)), &request.url);
        settle(&mut [&mut page, &mut popup]);
        (page, popup)
    }

    fn settle(windows: &mut [&mut Window]) {
        for _ in 0..12 {
            for window in windows.iter_mut() {
                window
                    .host
                    .input(InputEvent::AdvanceTime(10))
                    .expect("time");
            }
        }
    }

    fn read(window: &mut Window, source: &str) -> String {
        window.host.evaluate(source).expect("script")
    }

    #[test]
    fn a_sign_in_window_reports_back_and_closes() {
        let (mut page, mut popup) = pair(&[
            (
                "https://page.test/",
                Some("same-origin-allow-popups"),
                r#"<script>const heard = [];
                onmessage = e => heard.push([e.data.token, e.origin, e.source === w].join());
                const w = window.open("https://accounts.test/sign-in", "auth", "width=500,height=600");
                </script>"#,
            ),
            (
                "https://accounts.test/sign-in",
                None,
                r#"<script>
                function allow() {
                    opener.postMessage({ token: "lost" }, "https://wrong.test");
                    opener.postMessage({ token: "abc" }, "https://page.test");
                    window.close();
                }</script>"#,
            ),
        ]);
        assert_eq!(
            read(&mut page, "[w === null, w.closed].join()"),
            "false,false"
        );
        assert_eq!(
            read(
                &mut popup,
                "[name, opener === null, opener.closed, parent === window, length].join()"
            ),
            "auth,false,false,true,0"
        );
        read(&mut popup, "allow()");
        settle(&mut [&mut popup]);
        assert!(popup.tabs.closed.get());
        drop(popup);
        settle(&mut [&mut page]);
        assert_eq!(
            read(&mut page, "[heard.join('|'), w.closed].join()"),
            "abc,https://accounts.test,true,true"
        );
    }

    #[test]
    fn the_request_says_what_window_is_wanted() {
        let web = web(&[("https://page.test/", None, "")]);
        let mut page = window(&web, None, "https://page.test/");
        read(
            &mut page,
            r#"window.open("/a", "one", "width=500, height=600, left=-20,top=40"); window.open("/b", "_blank");
            window.open("", "", "popup"); window.open("/c", "one");"#,
        );
        settle(&mut [&mut page]);
        let asked = page.tabs.asked.borrow();
        let size = Size {
            width: 500.0,
            height: 600.0,
        };
        let wanted = |url: &str, name: &str, popup, size: Option<Size>| WindowRequest {
            url: url.into(),
            name: name.into(),
            popup,
            size,
            at: size.map(|_| (-20.0, 40.0)),
        };
        let requests: Vec<_> = asked.iter().map(|(request, _)| request.clone()).collect();
        assert_eq!(
            requests,
            [
                wanted("https://page.test/a", "one", true, Some(size)),
                wanted("https://page.test/b", "", false, None),
                wanted("about:blank", "", true, None),
            ]
        );
    }

    #[test]
    fn a_page_gets_one_window_for_each_click_and_none_without() {
        let web = web(&[(
            "https://page.test/",
            None,
            r#"<style>body { margin: 0 } a, p { display: block; height: 50px; margin: 0 }</style>
            <p>press</p><a target=_blank href="/link">link</a>
            <iframe srcdoc="<script>window.open('https://page.test/frame')</script>"></iframe>
            <script>
                const answers = [];
                const ask = name => answers.push(window.open("/" + name) !== null);
                const quietly = name => window.open("/" + name, "", "noopener");
                ask("load"); quietly("load");
                document.querySelector("a").click();
                setTimeout(() => ask("timer"), 20);
                const p = document.querySelector("p");
                p.onmousedown = () => ask("down");
                p.onclick = () => {
                    ask("click");
                    quietly("click");
                    document.querySelector("a").click();
                    setTimeout(() => ask("late"), 10);
                };
            </script>"#,
        )]);
        let tabs = Tabs {
            wants_a_click: Cell::new(true),
            ..Tabs::default()
        };
        let mut page = window_with(tabs, &web, None, "https://page.test/");
        settle(&mut [&mut page]);
        assert_eq!(read(&mut page, "answers.join()"), "false,false");
        let press = |page: &mut Window, y: f32| {
            let (x, button) = (20.0, PointerButton::Primary);
            for event in [
                InputEvent::PointerMove { x, y },
                InputEvent::PointerDown { x, y, button },
                InputEvent::PointerUp { x, y, button },
                InputEvent::Click { x, y },
            ] {
                page.host.input(event).expect("input");
            }
            settle(&mut [page]);
        };
        for _ in 0..2 {
            read(&mut page, "answers.length = 0; ''");
            press(&mut page, 20.0);
            assert_eq!(read(&mut page, "answers.join()"), "true,false,false");
        }
        press(&mut page, 70.0);
        let asked = page.tabs.asked.borrow();
        let windows: Vec<_> = asked.iter().map(|(request, _)| &*request.url).collect();
        assert_eq!(windows, ["https://page.test/down"; 2]);
        assert_eq!(*page.tabs.plain.borrow(), ["https://page.test/link"]);
    }

    #[test]
    fn a_page_that_wants_no_window_back_gets_none() {
        let web = web(&[("https://page.test/", None, "")]);
        let mut page = window(&web, None, "https://page.test/");
        let answers = read(
            &mut page,
            r#"[window.open("/a", "", "noopener"), window.open("/b", "", "noreferrer,popup"),
            window.open("javascript:1")].every(w => w === null)"#,
        );
        settle(&mut [&mut page]);
        assert_eq!(answers, "true");
        assert!(page.tabs.asked.borrow().is_empty());
        assert_eq!(
            *page.tabs.plain.borrow(),
            ["https://page.test/a", "https://page.test/b"]
        );
        let small = OpenIn::Popup {
            size: None,
            at: None,
        };
        assert_eq!(*page.tabs.places.borrow(), [OpenIn::Tab, small]);
        read(&mut page, "window.close()");
        settle(&mut [&mut page]);
        assert!(
            !page.tabs.closed.get(),
            "only a window a script opened closes"
        );
    }

    #[test]
    fn a_link_to_a_new_window_is_known_to_it_unless_rel_says_otherwise() {
        let web = web(&[(
            "https://page.test/",
            None,
            r#"<a id=blank target=_blank href=/a>x</a><a id=kept target=_BLANK rel=opener href=/b>x</a>
            <a id=named target=side href=/c>x</a><a id=again target=side href=/d>x</a>
            <a id=alone target=other rel="nofollow noreferrer" href=/e>x</a>
            <form target=_blank action=/f><input name=q value=1><button id=form></button></form>"#,
        )]);
        let mut page = window(&web, None, "https://page.test/");
        read(
            &mut page,
            "for (const link of [blank, kept, named, again, alone, form]) link.click();",
        );
        settle(&mut [&mut page]);
        let asked: Vec<_> = (page.tabs.asked.borrow().iter())
            .map(|(request, _)| format!("{} {}", request.url, request.name))
            .collect();
        assert_eq!(asked, ["https://page.test/b ", "https://page.test/c side"]);
        assert_eq!(
            *page.tabs.plain.borrow(),
            [
                "https://page.test/a",
                "https://page.test/e",
                "https://page.test/f?q=1"
            ]
        );
        assert_eq!(read(&mut page, "location.href"), "https://page.test/");
    }

    #[test]
    fn a_reserved_name_opens_in_the_window_it_stands_for() {
        let web = web(&[
            (
                "https://page.test/",
                None,
                r#"<iframe srcdoc="<script>window.close(); window.open('https://page.test/next', '_top')</script>"></iframe>"#,
            ),
            ("https://page.test/next", None, "<p>next</p>"),
            ("https://page.test/last", None, "<p>last</p>"),
        ]);
        let mut page = window(&web, None, "https://page.test/");
        settle(&mut [&mut page]);
        assert_eq!(read(&mut page, "location.href"), "https://page.test/next");
        assert_eq!(
            read(&mut page, "window.open('/last', '_self') === window"),
            "true"
        );
        settle(&mut [&mut page]);
        assert_eq!(read(&mut page, "location.href"), "https://page.test/last");
        assert!(page.tabs.asked.borrow().is_empty() && page.tabs.plain.borrow().is_empty());
    }

    #[test]
    fn an_address_shows_only_to_its_own_origin() {
        let probe = r#"const href = w => { try { return w.location.href; } catch (e) { return e.name; } };"#;
        let page = format!(
            r#"<script>{probe} const w = window.open("https://accounts.test/a?key=1#x");</script>"#
        );
        let away = format!("<script>{probe}</script>");
        let pages: Pages = Box::leak(Box::new([
            ("https://page.test/", None, &*page.leak()),
            ("https://accounts.test/a?key=1", None, &*away.leak()),
            ("https://page.test/back?code=7", None, "<p>back</p>"),
        ]));
        let (mut page, mut popup) = pair(pages);
        assert_eq!(read(&mut page, "href(w)"), "SecurityError");
        assert_eq!(read(&mut popup, "href(opener)"), "SecurityError");
        read(
            &mut popup,
            "location.href = 'https://page.test/back?code=7'",
        );
        settle(&mut [&mut popup, &mut page]);
        assert_eq!(
            read(&mut page, "[href(w), w.location.search].join()"),
            "https://page.test/back?code=7,?code=7"
        );
    }

    #[test]
    fn the_opener_sends_its_window_on_and_closes_it() {
        let (mut page, mut popup) = pair(&[
            (
                "https://page.test/",
                None,
                r#"<script>const w = window.open("https://a.test/");</script>"#,
            ),
            ("https://a.test/", None, ""),
            ("https://b.test/", None, ""),
        ]);
        read(&mut page, "w.location = 'https://b.test/'");
        settle(&mut [&mut page, &mut popup]);
        assert_eq!(read(&mut popup, "location.href"), "https://b.test/");
        assert_eq!(read(&mut popup, "opener === null"), "false");
        read(&mut page, "w.close()");
        settle(&mut [&mut page, &mut popup]);
        assert!(popup.tabs.closed.get());
    }

    #[test]
    fn a_policy_parts_a_page_from_the_window_it_opened() {
        let (mut page, mut popup) = pair(&[
            (
                "https://page.test/",
                None,
                r#"<script>const w = window.open("https://a.test/");</script>"#,
            ),
            ("https://a.test/", Some("same-origin"), ""),
        ]);
        assert_eq!(read(&mut popup, "opener === null"), "true");
        assert_eq!(read(&mut page, "w.closed"), "true");
    }

    #[test]
    fn a_frame_of_another_site_talks_with_the_window_it_opened() {
        let (mut page, mut popup) = pair(&[
            (
                "https://page.test/",
                None,
                r#"<script>const heard = []; onmessage = e => heard.push(e.data);</script>
                <iframe src="https://button.test/"></iframe>"#,
            ),
            (
                "https://button.test/",
                None,
                r#"<script>
                const w = window.open("https://button.test/select");
                onmessage = e => parent.postMessage([e.data, e.origin, e.source === w].join(), "*");
                </script>"#,
            ),
            (
                "https://button.test/select",
                None,
                r#"<script>opener.postMessage("chosen", "https://button.test");
                opener.parent.postMessage("direct", "https://page.test");</script>"#,
            ),
        ]);
        settle(&mut [&mut page, &mut popup]);
        let heard = read(&mut page, "heard.sort().join('|')");
        assert_eq!(heard, "chosen,https://button.test,true|direct");
    }
}
