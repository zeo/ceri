// pages that were left and can be shown again as they were, for going back and forward without
// loading them. one that is kept stands still: nothing of it runs until it is shown

use super::{
    AppUrl, Browser, HistoryState, NavigationError, NavigationStatus, Page, ResourceBundle,
    UserPreferences,
};
use crate::font::{WebFaces, WebFontFetcher, WebFontSender};
use crate::script::remote::Sandbox;
use crate::script::window_pairs::OpenerPolicy;
use std::time::{Duration, Instant};

const KEPT_PAGES: usize = 3;
const KEPT_FOR: Duration = Duration::from_secs(10 * 60);

// what the browser holds for the page it shows and exchanges when it shows another
pub(super) struct Surroundings {
    resources: ResourceBundle,
    faces: WebFaces,
    font_fetcher: Option<WebFontFetcher>,
    font_sender: Option<WebFontSender>,
    opener_policy: OpenerPolicy,
    url: Option<AppUrl>,
    user_stylesheet: Option<String>,
    preferences: UserPreferences,
    zoom: f32,
}

pub(super) struct Kept {
    page: Page,
    around: Surroundings,
    document_id: u64,
    // the history entry it was left at
    index: usize,
    left_at: Instant,
}

impl Browser {
    // whether the page may be shown again after another; asked before it hears that it is left
    fn can_keep_page(&mut self) -> bool {
        if !self.web_mode
            || self.embedding.is_some()
            || self.last_navigation_failure.is_some()
            || self.has_windows()
            || self.inspection.attached()
        {
            return false;
        }
        self.can_rest()
    }

    fn can_rest(&mut self) -> bool {
        self.page.as_mut().is_some_and(|page| {
            page.storable
                && page.unfinished.is_none()
                && page.runtime.can_rest()
                && (page.embedded.get_mut().values_mut()).all(|frame| {
                    let frame = frame.browser_mut();
                    !frame.fonts.awaits_web_faces() && frame.can_rest()
                })
        })
    }

    // takes what belongs to the page that is about to be left; what the next one needs
    // takes its place
    pub(super) fn take_surroundings(&mut self) -> Surroundings {
        Surroundings {
            resources: self.resources.clone(),
            faces: self.fonts.web_faces(),
            font_fetcher: self.fonts.web_font_fetcher(),
            font_sender: self.fonts.web_font_sender(),
            opener_policy: self.opener_policy(),
            url: self.current_url.clone(),
            user_stylesheet: self.user_stylesheet.clone(),
            preferences: self.preferences.clone(),
            zoom: self.zoom,
        }
    }

    pub(super) fn leave_page_for_another(&mut self, around: &Surroundings) {
        let rests = !around.faces.awaited() && self.can_keep_page();
        self.leave_page(rests);
    }

    // keeps the page if it was told that it may be shown again, and lets it go otherwise
    pub(super) fn put_page_away(&mut self, around: Surroundings) {
        let kept = self.page.as_ref().is_some_and(|page| page.runtime.rests());
        if let (true, Some(document_id), Some(index)) =
            (kept, self.current_document_id, self.history_index)
        {
            self.clear_shown();
            if let Some(mut page) = self.page.take() {
                page.runtime.clear_measured();
                self.kept.push(Kept {
                    page,
                    around,
                    document_id,
                    index,
                    left_at: Instant::now(),
                });
            }
            crate::release_memory();
        } else {
            self.drop_page();
        }
        while self.kept.len() > KEPT_PAGES {
            self.kept.remove(0).drop();
        }
    }

    // lets go of the pages that history no longer leads to, that were left long ago or that
    // the page shown waits for
    pub(super) fn sort_out_kept_pages(&mut self) {
        if self.kept.is_empty() {
            return;
        }
        let ids = &self.history_document_ids;
        let (kept, gone) = std::mem::take(&mut self.kept)
            .into_iter()
            .partition(|kept| {
                kept.left_at.elapsed() < KEPT_FOR
                    && ids.get(kept.index) == Some(&kept.document_id)
                    && self.content_scripts.as_ref().is_none_or(|scripts| {
                        scripts.revision() == kept.page.runtime.content_revision
                    })
                    && !kept.page.is_waited_for()
            });
        self.kept = kept;
        gone.into_iter().for_each(Kept::drop);
    }

    pub(crate) fn drop_kept_pages(&mut self) {
        std::mem::take(&mut self.kept)
            .into_iter()
            .for_each(Kept::drop);
    }

    // shows the page of a history entry again as it was left, if it was kept
    pub(super) fn return_to_kept_page(
        &mut self,
        target: usize,
        state: &HistoryState,
    ) -> Result<Option<NavigationStatus>, NavigationError> {
        // an inspector follows a page from its start
        if self.inspection.attached() {
            return Ok(None);
        }
        self.sort_out_kept_pages();
        let document_id = self.history_document_ids[target];
        let Some(at) = (self.kept.iter()).position(|kept| kept.document_id == document_id) else {
            return Ok(None);
        };
        if !self.confirm_leaving() {
            return Ok(Some(NavigationStatus::Loaded));
        }
        let Kept {
            page,
            around,
            index,
            ..
        } = self.kept.remove(at);
        let left = self.take_surroundings();
        self.leave_page_for_another(&left);
        self.persist_storage()?;
        self.put_page_away(left);

        self.page = Some(page);
        self.resources = around.resources;
        self.fonts.set_web_faces(around.faces);
        self.fonts.set_web_font_fetcher(around.font_fetcher);
        self.fonts.set_web_font_sender(around.font_sender);
        if let Some(url) = &around.url {
            self.show_to_windows(url, around.opener_policy);
        }
        if let Some(page) = &self.page {
            let document = page.document.borrow();
            let sandbox = Sandbox::asked_by(document.content_security_policy());
            page.runtime.window_link().narrow(sandbox);
        }
        self.current_url = around.url;
        self.current_document_id = Some(document_id);
        self.history_index = Some(index);
        self.last_navigation_failure = None;
        self.forget_pointer();

        // what changed in the browser while the page was away
        let css = std::mem::replace(&mut self.user_stylesheet, around.user_stylesheet);
        self.set_user_stylesheet(css);
        let metrics = self.effective_viewport_metrics();
        if let Some(page) = self.page.as_mut() {
            if (self.zoom - around.zoom).abs() >= 1e-4 {
                page.layout_inputs.borrow_mut().motion.forget_read();
            }
            page.runtime.set_viewport_metrics(metrics);
            page.runtime.set_frame_interval(self.frame_interval);
            page.runtime.set_pointer_modifiers(self.pointer_modifiers);
            page.runtime.start_hidden(!self.visible);
            page.runtime.start_focused(self.focused);
        }
        self.set_muted(self.muted);
        self.set_pointer_lock(self.pointer_lock);
        match self.preferences == around.preferences {
            true => self.evaluate_media_queries(),
            false => self.set_user_preferences(self.preferences.clone()),
        }
        self.tell_embedded(&crate::host::InputEvent::Visible(self.visible));

        let url = self.history[index].clone();
        let at = if index == target {
            state
        } else {
            &self.history_states[index]
        };
        let (entries, offset) = self.navigation_entries(&url, at, index, false, Some(document_id));
        let length = self.history.len();
        if let Some(page) = self.page.as_mut() {
            page.runtime.set_history_position(length, index);
            page.runtime.set_navigation_entries(entries, offset);
        }
        if let Some(watch) = self
            .page
            .as_mut()
            .and_then(|p| p.runtime.navigation_watch.as_mut())
        {
            watch.restore();
        }
        self.return_to_page();
        if index != target {
            return self.show_entry_of_page(target, state).map(Some);
        }
        self.process_pending_navigation()?;
        Ok(Some(NavigationStatus::Loaded))
    }

    fn return_to_page(&mut self) {
        if let Some(page) = &mut self.page {
            page.runtime.return_to_page();
        }
        self.each_embedded(|host| {
            host.browser_mut().return_to_page();
            Ok(1)
        });
    }
}

impl Page {
    fn is_waited_for(&self) -> bool {
        self.runtime.is_waited_for()
            || (self.embedded.borrow().values())
                .filter_map(|frame| frame.browser().page.as_ref())
                .any(Page::is_waited_for)
    }
}

impl Kept {
    fn drop(self) {
        self.page.runtime.release_heap();
        crate::release_memory();
    }
}

#[cfg(test)]
mod tests {
    use super::super::{
        ResourceCacheMode, ResourceProvider, ResourceRequest, ResourceResponse, Size,
    };
    use super::*;
    use crate::navigation::Resource;
    use std::cell::RefCell;
    use std::collections::BTreeMap;
    use std::rc::Rc;

    #[derive(Default)]
    struct Site {
        pages: BTreeMap<&'static str, (String, Option<&'static str>)>,
        asked: RefCell<Vec<(String, ResourceCacheMode)>>,
    }

    impl ResourceProvider for Site {
        fn provide(&self, _: &AppUrl) -> Result<Option<Resource>, NavigationError> {
            Ok(None)
        }

        fn provide_response(
            &self,
            request: &ResourceRequest,
        ) -> Result<Option<ResourceResponse>, NavigationError> {
            let url = request.url().to_string();
            if request.url().path() == "/font" {
                self.asked
                    .borrow_mut()
                    .push((url, request.cache_mode().clone()));
                let font = include_bytes!("../../tests/fixtures/fonts/ceri-test.woff2");
                return ResourceResponse::new(200, "font/woff2", BTreeMap::new(), font.to_vec())
                    .map(Some);
            }
            if request.url().path() == "/reel.mp4" {
                return ResourceResponse::new(200, "video/mp4", BTreeMap::new(), b"reel".to_vec())
                    .map(Some);
            }
            let Some((html, caching)) = self.pages.get(request.url().path()) else {
                return Ok(None);
            };
            self.asked
                .borrow_mut()
                .push((url, request.cache_mode().clone()));
            let headers = (caching.iter())
                .map(|value| ("cache-control".to_string(), value.to_string()))
                .collect();
            ResourceResponse::new(200, "text/html", headers, html.clone().into_bytes()).map(Some)
        }
    }

    const HOME: &str = r#"<p id="out">0</p><div style="height: 5000px"></div><script>
        let count = 0;
        const out = document.getElementById("out");
        setInterval(() => out.textContent = ++count, 100);
        for (const name of ["load", "pageshow", "pagehide", "popstate"])
            addEventListener(name, event => console.log(name, event.persisted, location.pathname));
    </script>"#;

    fn site(home: &str, caching: Option<&'static str>) -> (Browser, Rc<Site>) {
        let site = Rc::new(Site {
            pages: [
                ("/", (home.to_string(), caching)),
                ("/next", ("<p>next</p>".to_string(), None)),
                ("/again", (home.to_string(), None)),
                (
                    "/late",
                    (
                        "<p>late</p><script defer src='data:,1'></script><script defer src='data:,2'></script>".to_string(),
                        None,
                    ),
                ),
            ]
            .into(),
            asked: RefCell::default(),
        });
        let mut browser = Browser::with_resource_provider(ResourceBundle::default(), site.clone())
            .with_web_mode(true);
        let viewport = Size {
            width: 400.0,
            height: 300.0,
        };
        browser.set_viewport(viewport, 1.0);
        browser.navigate("https://a.test/").expect("home loads");
        browser.advance_time(250).expect("home runs");
        (browser, site)
    }

    fn logs(browser: &mut Browser) -> Vec<String> {
        browser.flush_console_logs();
        (browser.console_logs.drain(..))
            .map(|(_, text)| text)
            .collect()
    }

    #[test]
    fn going_back_shows_the_page_as_it_was_left_without_asking_for_it() {
        let (mut browser, site) = site(HOME, Some("max-age=0"));
        browser.set_document_scroll_offset(0.0, 700.0);
        assert_eq!(browser.evaluate_script("count").as_deref(), Ok("2"));
        browser.navigate("https://a.test/next").expect("next loads");
        browser.advance_time(5_000).expect("next runs");
        logs(&mut browser);

        assert!(browser.back().expect("back"));
        assert_eq!(site.asked.borrow().len(), 2);
        assert_eq!(
            browser.current_url_string().as_deref(),
            Some("https://a.test/")
        );
        assert_eq!(browser.evaluate_script("count").as_deref(), Ok("2"));
        assert_eq!(browser.document_scroll_offset().1, 700.0);
        assert_eq!(logs(&mut browser), ["pageshow true /"]);
        browser.advance_time(100).expect("home goes on");
        assert_eq!(browser.evaluate_script("count").as_deref(), Ok("3"));

        // the page gone back from was kept in its turn
        assert!(browser.can_go_forward());
        assert!(browser.forward().expect("forward"));
        assert_eq!(site.asked.borrow().len(), 2);
        assert_eq!(
            browser
                .evaluate_script("document.body.textContent")
                .as_deref(),
            Ok("next")
        );
        assert_eq!(
            browser.evaluate_script("history.length").as_deref(),
            Ok("2")
        );

        browser.reload().expect("reload");
        let last = site.asked.borrow().last().cloned();
        let reloaded = (
            "https://a.test/next".to_string(),
            ResourceCacheMode::NoCache,
        );
        assert_eq!(last, Some(reloaded));
    }

    #[test]
    fn a_page_that_cannot_stand_still_is_loaded_again() {
        let plain = "<script>onpagehide = event => localStorage.kept = event.persisted;</script>";
        for (added, caching, kept) in [
            ("", None, true),
            ("", Some("private, no-store"), false),
            (
                "<script>addEventListener('unload', () => localStorage.kept = 'unload');</script>",
                None,
                true,
            ),
            ("<body onunload='localStorage.kept = 1'>", None, true),
            (
                "<script>new Worker('data:text/javascript,1');</script>",
                None,
                false,
            ),
            (
                "<script>new SharedWorker('data:text/javascript,1');</script>",
                None,
                false,
            ),
            (
                "<script>navigator.locks.request('a', () => new Promise(() => {}));</script>",
                None,
                false,
            ),
        ] {
            let (mut browser, site) = site(&format!("{added}{plain}"), caching);
            browser.navigate("https://a.test/next").expect("next loads");
            assert_eq!(
                browser.evaluate_script("localStorage.kept").as_deref(),
                Ok(kept.to_string().as_str()),
                "{added}"
            );
            browser.back().expect("back");
            let asked = site.asked.borrow();
            assert_eq!(asked.len(), if kept { 2 } else { 3 }, "{added} {caching:?}");
            assert_eq!(asked[1].1, ResourceCacheMode::Default);
            if !kept {
                assert_eq!(asked[2].1, ResourceCacheMode::ForceCache);
            }
        }
    }

    #[test]
    fn going_back_past_an_entry_a_kept_page_pushed_tells_it_where_it_is() {
        let (mut browser, site) = site(HOME, None);
        browser
            .evaluate_script("history.pushState('two', '', '/two')")
            .expect("a pushed entry");
        browser.navigate("https://a.test/next").expect("next loads");
        logs(&mut browser);
        assert!(browser.go(-2).expect("back by two"));
        assert_eq!(site.asked.borrow().len(), 2);
        assert_eq!(
            logs(&mut browser),
            ["pageshow true /two", "popstate undefined /"]
        );
        assert_eq!(
            browser.current_url_string().as_deref(),
            Some("https://a.test/")
        );
        assert_eq!(
            browser.evaluate_script("history.state").as_deref(),
            Ok("null")
        );
        assert!(browser.forward().expect("forward"));
        assert_eq!(
            browser.evaluate_script("history.state").as_deref(),
            Ok("two")
        );
    }

    #[test]
    fn a_kept_page_follows_what_changed_and_goes_once_nothing_leads_to_it() {
        let (mut browser, _) = site("<style>p { color: rgb(1, 2, 3); }</style><p>home</p>", None);
        browser.navigate("https://a.test/next").expect("next loads");
        let narrow = Size {
            width: 200.0,
            height: 300.0,
        };
        browser.set_viewport(narrow, 1.0);
        browser.set_user_stylesheet(Some("p { color: rgb(9, 9, 9) !important; }".to_string()));
        browser.back().expect("back");
        let seen = "innerWidth + ' ' + getComputedStyle(document.querySelector('p')).color";
        assert_eq!(
            browser.evaluate_script(seen).as_deref(),
            Ok("200 rgb(9, 9, 9)")
        );
        assert_eq!(browser.kept.len(), 1);
        for n in 0..5 {
            browser
                .navigate(&format!("https://a.test/next?{n}"))
                .expect("next loads");
            assert!(browser.kept.len() <= KEPT_PAGES);
        }
        browser.go(-5).expect("back to the start");
        browser.navigate("https://a.test/next").expect("next loads");
        assert_eq!(browser.kept.len(), 1);
    }

    #[test]
    fn a_kept_page_has_its_own_fonts_again() {
        const FONT: &str = r#"<style>@font-face { font-family: Own; src: url(/font) }
            span { font: 40px Own, monospace }</style><span>ABAB</span>"#;
        const WIDTH: &str = "document.querySelector('span').getBoundingClientRect().width";
        let (mut browser, site) = site(FONT, None);
        let own = browser.evaluate_script(WIDTH).expect("a width");
        browser.navigate("https://a.test/next").expect("next loads");
        browser
            .evaluate_script(
                "document.body.innerHTML = '<span style=\"font: 40px Own, monospace\">ABAB</span>'",
            )
            .expect("text of the next page");
        assert_ne!(browser.evaluate_script(WIDTH), Ok(own.clone()));
        browser.back().expect("back");
        assert_eq!(browser.evaluate_script(WIDTH), Ok(own));
        assert_eq!(site.asked.borrow().len(), 3);

        // a page that names the same font takes the one that is here
        browser
            .navigate("https://a.test/again")
            .expect("again loads");
        browser.evaluate_script(WIDTH).expect("a width");
        assert_eq!(site.asked.borrow().len(), 4);
    }

    #[test]
    fn going_back_from_a_page_that_is_still_loading_shows_the_kept_one() {
        let (mut browser, site) = site(HOME, None);
        browser.draw_early();
        browser.navigate("https://a.test/late").expect("late loads");
        browser
            .finish_page(Some(Duration::ZERO))
            .expect("the first script runs");
        assert!(browser.is_unfinished());
        logs(&mut browser);

        assert!(browser.back().expect("back"));
        assert!(!browser.is_unfinished());
        assert_eq!(logs(&mut browser), ["pageshow true /"]);
        browser.advance_time(100).expect("home goes on");
        assert_eq!(browser.evaluate_script("count").as_deref(), Ok("3"));

        // the page that had not loaded is loaded from its start
        assert!(browser.kept.is_empty());
        assert!(browser.forward().expect("forward"));
        assert!(browser.is_unfinished());
        assert_eq!(site.asked.borrow().len(), 3);
    }

    // the reel with a sound track, if it has one
    #[cfg(feature = "media")]
    struct Heard(bool);

    #[cfg(feature = "media")]
    impl crate::MediaDecoder for Heard {
        fn open(&self, source: &crate::MediaSource) -> Result<Box<dyn crate::VideoReader>, String> {
            super::super::tests::Reel.open(source)
        }

        fn can_play(&self, mime_type: &str) -> &'static str {
            super::super::tests::Reel.can_play(mime_type)
        }

        fn open_audio(
            &self,
            _: &crate::MediaSource,
        ) -> Result<Box<dyn crate::sound::AudioReader>, String> {
            match self.0 {
                true => Ok(Box::new(Hum(0.0))),
                false => Err("it has no sound".into()),
            }
        }
    }

    #[cfg(feature = "media")]
    struct Hum(f64);

    #[cfg(feature = "media")]
    impl crate::sound::AudioReader for Hum {
        fn info(&self) -> crate::sound::AudioInfo {
            crate::sound::AudioInfo {
                rate: 8_000,
                channels: 1,
                duration: 1.0,
            }
        }

        fn seek(&mut self, seconds: f64) -> Result<(), String> {
            self.0 = seconds;
            Ok(())
        }

        fn read(&mut self) -> Result<Option<crate::sound::AudioChunk>, String> {
            let time = self.0;
            self.0 += 0.1;
            Ok((time < 1.0).then(|| crate::sound::AudioChunk {
                time,
                samples: vec![0.1; 800],
            }))
        }
    }

    #[cfg(feature = "media")]
    #[test]
    fn a_silent_video_stands_still_while_its_page_is_kept_and_a_heard_one_is_loaded_again() {
        const VIDEO: &str = "<video id=v src=/reel.mp4 muted loop></video>";
        for (muted, sounds, asked) in [(true, true, 2), (false, false, 2), (false, true, 3)] {
            let (browser, site) = site(VIDEO, None);
            let decoder = std::sync::Arc::new(Heard(sounds));
            let mut browser = browser.with_media_decoder(decoder);
            browser.reload().expect("the page takes up the decoder");
            site.asked.borrow_mut().pop();
            let play = format!("v.muted = {muted}; v.play(); 0");
            browser.evaluate_script(&play).expect("it plays");
            let until = Instant::now() + Duration::from_secs(10);
            while browser.evaluate_script("v.currentTime > 0.2").as_deref() != Ok("true") {
                assert!(Instant::now() < until, "the video does not start");
                std::thread::sleep(Duration::from_millis(1));
                browser.pump().expect("media pumps");
                browser.advance_time(10).expect("home runs");
            }
            let time = browser.evaluate_script("v.currentTime");
            browser.navigate("https://a.test/next").expect("next loads");
            browser.advance_time(700).expect("next runs");
            browser.back().expect("back");
            assert_eq!(site.asked.borrow().len(), asked, "{muted} {sounds}");
            if asked == 2 {
                assert_eq!(browser.evaluate_script("v.currentTime"), time);
                assert_eq!(browser.evaluate_script("v.paused").as_deref(), Ok("false"));
                browser.advance_time(50).expect("home goes on");
                assert_ne!(browser.evaluate_script("v.currentTime"), time);
            }
        }
    }

    #[test]
    fn a_page_with_a_database_open_is_kept_until_another_wants_a_newer_version() {
        const HOME: &str = "<script>const asked = indexedDB.open('d', 1);
            asked.onupgradeneeded = () => asked.result.createObjectStore('s');</script>";
        let run = |browser: &mut Browser, script: &str| {
            browser.evaluate_script(script).expect("script runs");
            for _ in 0..20 {
                browser.advance_time(10).expect("the page runs");
            }
        };
        let (mut browser, site) = site(HOME, None);
        run(&mut browser, "0");
        browser.navigate("https://a.test/next").expect("next loads");
        browser.back().expect("back");
        assert_eq!(site.asked.borrow().len(), 2);
        run(
            &mut browser,
            "const put = asked.result.transaction('s', 'readwrite').objectStore('s').put(1, 1);
            put.onsuccess = () => document.title = 'written'",
        );
        assert_eq!(
            browser.evaluate_script("document.title").as_deref(),
            Ok("written")
        );

        browser.navigate("https://a.test/next").expect("next loads");
        assert_eq!(browser.kept.len(), 1);
        run(
            &mut browser,
            "const newer = indexedDB.open('d', 2); newer.onsuccess = () => document.title = 'open'",
        );
        assert_eq!(
            browser.evaluate_script("document.title").as_deref(),
            Ok("open")
        );
        assert!(browser.kept.is_empty());
    }

    #[test]
    fn freeing_what_a_load_left_behind_leaves_kept_pages_alone() {
        let (mut browser, site) = site(HOME, None);
        browser.navigate("https://a.test/next").expect("next loads");
        browser.trim_runtime();
        browser.back().expect("back");
        assert_eq!(site.asked.borrow().len(), 2);
        browser.drop_kept_pages();
        browser.forward().expect("forward");
        assert_eq!(site.asked.borrow().len(), 3);
    }
}
