// the pictures of a page on the open web, fetched and decoded on threads of their own: elements
// and layout ask for one by its address and go on without it until it has come

use super::netfetch::{Answered, Asked, Exchanges, Sending};
use super::realm::Native;
use super::*;
use crate::animated::Animation;
use crate::csp::{Directive, Initiator};
use crate::image::Image;
use crate::navigation::Referral;

enum Stage {
    Fetching(ahead::Incoming<(Answered, Exchanges)>),
    Decoding(ahead::Incoming<Option<Decoded>>),
}

enum Arrival {
    Answer(Option<Box<(Answered, Exchanges)>>),
    Picture(Option<Decoded>),
}

impl Stage {
    // what has come of it, none while it is on its way
    fn poll(&self) -> Option<Arrival> {
        Some(match self {
            Self::Fetching(incoming) => Arrival::Answer(incoming.poll()?.ok().map(Box::new)),
            Self::Decoding(incoming) => Arrival::Picture(incoming.poll()?.ok().flatten()),
        })
    }
}

pub(super) struct Decoded {
    image: Arc<Image>,
    animation: Option<Animation>,
}

impl Decoded {
    pub(super) fn new(bytes: &[u8], mime_type: &str) -> Option<Self> {
        let image = Arc::new(crate::image::decode_image(bytes, mime_type).ok()?);
        Some(Self {
            animation: Animation::new(bytes, image.clone(), 0),
            image,
        })
    }
}

struct Coming {
    // its place among all that were sent for
    order: u64,
    asked: Asked,
    stage: Stage,
    // the elements it loads for, as they were then, and whether the page's load waits for them
    elements: BTreeMap<u64, (NodeId, u64, bool)>,
    // layout draws it as a background or a marker
    drawn: bool,
    // whether the page may have its pixels, once its answer has come
    readable: bool,
}

// a picture's address and the credentials mode it is asked for with cors, as what comes without
// may be shown where the page can't read it
type Wanted = (String, Option<&'static str>);

#[derive(Default)]
pub(super) struct Pictures {
    coming: RefCell<HashMap<Wanted, Coming>>,
    sent: Cell<u64>,
    // moving ones that came since the page last drew
    moving: RefCell<Vec<Animation>>,
    // how many layout asked for have come
    drawn: Cell<u64>,
    // the frames whose load events wait for one
    frames: Vec<(NodeId, u32)>,
}

impl Pictures {
    fn next_order(&self) -> u64 {
        self.sent.replace(self.sent.get() + 1)
    }

    pub(super) fn is_coming(&self, url: &str) -> bool {
        self.coming.borrow().keys().any(|(coming, _)| coming == url)
    }

    pub(super) fn hold_page(&self) -> bool {
        (self.coming.borrow().values())
            .any(|coming| coming.elements.values().any(|&(.., holds)| holds))
    }

    pub(super) fn nodes(&self) -> Vec<NodeId> {
        let coming = self.coming.borrow();
        (coming.values())
            .flat_map(|coming| coming.elements.values().map(|&(node, ..)| node))
            .collect()
    }

    // an element that loads something else now; what nobody waits for is not sent any more
    pub(super) fn forget(&self, url: &str, ticket: u64) {
        self.coming.borrow_mut().retain(|(wanted, _), coming| {
            wanted != url
                || coming.elements.remove(&ticket).is_none()
                || coming.drawn
                || !coming.elements.is_empty()
        });
    }
}

impl ScriptRuntime {
    // sends for a picture unless it is on its way. false when it has to be loaded in place,
    // which is also what tells the page of one its policy refuses
    fn send_for_picture(
        &self,
        frame: Option<NodeId>,
        url: &str,
        crossorigin: Option<&'static str>,
        referral: Referral,
    ) -> bool {
        let wanted = (url.to_string(), crossorigin);
        if self.pictures.coming.borrow().contains_key(&wanted) {
            return true;
        }
        if !self.web_mode {
            return false;
        }
        let Some(provider) = self.provider_in(frame).and_then(|held| held.shared()) else {
            return false;
        };
        let Some(address) = AppUrl::parse_web(url).ok().filter(AppUrl::is_web) else {
            return false;
        };
        let policies = self.policies_in(frame);
        if (policies.url(Directive::Img, url, Initiator::default())).is_err() {
            return false;
        }
        let request = ResourceRequest::get(address.clone())
            .with_destination(ResourceDestination::Image)
            .referred_by(referral)
            .guarded(policies.guard(Directive::Img, Initiator::default()))
            .accepting(crate::image::ACCEPTED);
        let asked = Asked {
            url: address,
            request: request.clone(),
            policy: cors::RequestPolicy::default().for_element(crossorigin),
            kind: "Image",
        };
        let page = self.cors_page();
        let sending = Sending {
            resources: self.resources.clone().unwrap_or_default(),
            request,
            redirect: FetchRedirectMode::Follow,
            route: Route::new(page.as_deref()),
            web: page.map(|page| cors::WebFetch::new(page, &asked.policy, self.preflights.clone())),
            kind: "Image",
        };
        let Some(incoming) = self.send_apart(provider, sending, false) else {
            return false;
        };
        self.pictures.coming.borrow_mut().insert(
            wanted,
            Coming {
                order: self.pictures.next_order(),
                asked,
                stage: Stage::Fetching(incoming),
                drawn: false,
                readable: false,
                elements: BTreeMap::new(),
            },
        );
        true
    }

    // a ticket keeps delivery in registration order even when an element changes sources
    pub(super) fn send_for_image(
        &self,
        node: NodeId,
        generation: u64,
        url: &str,
        holds_page: bool,
        previous: Option<u64>,
    ) -> Option<u64> {
        let (crossorigin, policy) = {
            let document = self.document.borrow();
            (
                cors::crossorigin(&document, node),
                super::referrer::asked_policy(&document, node),
            )
        };
        let frame = self.frame_around(node);
        let (client, own) = self.client(frame);
        let policy = if policy.is_empty() { own } else { policy };
        if !self.send_for_picture(frame, url, crossorigin, (Some(Box::new(client)), policy)) {
            return None;
        }
        let mut coming = self.pictures.coming.borrow_mut();
        let wanted = (url.to_string(), crossorigin);
        let elements = &mut coming.get_mut(&wanted).expect("sent for above").elements;
        if let Some(previous) = previous {
            elements.remove(&previous);
        }
        let ticket = self.pictures.next_order();
        elements.insert(ticket, (node, generation, holds_page));
        Some(ticket)
    }

    // whether a picture layout draws is on its way, sent for now if need be
    pub(crate) fn send_for_drawn(&self, url: &str, policy: &'static str) -> bool {
        let sent = self.send_for_picture(None, url, None, (None, policy));
        let wanted = (url.to_string(), None);
        if sent && let Some(coming) = self.pictures.coming.borrow_mut().get_mut(&wanted) {
            coming.drawn = true;
        }
        sent
    }

    // whether an element's picture has yet to come, whoever asks for it
    pub(crate) fn image_coming(&self, node: NodeId) -> bool {
        (self.image_loads.get(&node)).is_some_and(|load| {
            load.pending() && (load.url()).is_some_and(|url| self.pictures.is_coming(url))
        })
    }

    pub(crate) fn drawn_pictures(&self) -> u64 {
        self.pictures.drawn.get()
    }

    pub(crate) fn take_moving_pictures(&self) -> Vec<Animation> {
        std::mem::take(&mut *self.pictures.moving.borrow_mut())
    }

    // readable is whether the page may have its pixels
    pub(super) fn keep_picture(
        &self,
        url: &str,
        decoded: Option<Decoded>,
        readable: bool,
    ) -> Option<Arc<Image>> {
        let image = decoded.map(|decoded| {
            if let Some(mut animation) = decoded.animation {
                animation.start(self.now());
                self.pictures.moving.borrow_mut().push(animation);
            }
            decoded.image
        });
        self.cache_image(url.to_string(), image.clone(), readable);
        image
    }

    // calls a frame's load again once another picture has come
    pub(super) fn hold_frame(&mut self, owner: NodeId, id: u32) {
        self.pictures.frames.push((owner, id));
    }

    // takes up what the threads did since the last turn; the count is of pictures that came
    pub(super) fn pump_pictures(&mut self) -> usize {
        let mut arrived: Vec<_> = (self.pictures.coming.borrow().iter())
            .filter_map(|(wanted, coming)| {
                Some((coming.order, wanted.clone(), coming.stage.poll()?))
            })
            .collect();
        arrived.sort_unstable_by_key(|&(order, ..)| order);
        let mut came = 0;
        let mut drawn = false;
        for (_, wanted, arrival) in arrived {
            let decoded = match arrival {
                Arrival::Picture(decoded) => decoded,
                Arrival::Answer(answer) => match self.decode_answer(&wanted, answer) {
                    Ok(decoded) => decoded,
                    Err(incoming) => {
                        let mut coming = self.pictures.coming.borrow_mut();
                        if let Some(coming) = coming.get_mut(&wanted) {
                            coming.stage = Stage::Decoding(incoming);
                        }
                        continue;
                    }
                },
            };
            let Some(coming) = self.pictures.coming.borrow_mut().remove(&wanted) else {
                continue;
            };
            came += 1;
            drawn |= coming.drawn;
            let (url, _) = wanted;
            // a server can refuse with cors what others show without
            if decoded.is_some() || !self.holds_picture(&url) {
                self.keep_picture(&url, decoded, coming.readable);
            }
            for (node, generation, _) in coming.elements.into_values() {
                self.image_answered(node, generation);
            }
        }
        if came == 0 {
            return 0;
        }
        if drawn {
            self.pictures.drawn.set(self.pictures.drawn.get() + 1);
            // a measure made without its size
            self.invalidate_sizes();
        }
        self.release_picture_waiters();
        came
    }

    pub(super) fn release_picture_waiters(&mut self) {
        for (owner, id) in std::mem::take(&mut self.pictures.frames) {
            self.schedule_native_task(Native::Frame(frames::FrameMethod::Loaded(owner, id)));
        }
        self.release_page_load();
    }

    // the picture an answer holds, or what will bring it from the thread that decodes it
    fn decode_answer(
        &mut self,
        wanted: &Wanted,
        answer: Option<Box<(Answered, Exchanges)>>,
    ) -> Result<Option<Decoded>, ahead::Incoming<Option<Decoded>>> {
        let sent = (self.pictures.coming.borrow().get(wanted)).map(|coming| coming.asked.clone());
        let (Some(answer), Some(asked)) = (answer, sent) else {
            return Ok(None);
        };
        let (answered, exchanges) = *answer;
        crate::netlog::adopt(exchanges);
        let Ok(Value::Response(response)) = self.conclude_fetch(asked, answered) else {
            return Ok(None);
        };
        if !(200..300).contains(&response.status) {
            return Ok(None);
        }
        if let Some(coming) = self.pictures.coming.borrow_mut().get_mut(wanted) {
            coming.readable = response.response_type != "opaque";
        }
        let bytes = std::mem::take(&mut response.body.borrow_mut().bytes);
        let mime_type = response.mime_type.clone();
        // a drawing measures its text with the fonts this thread has at hand
        if !crate::image::is_photo(&bytes) {
            return Ok(Decoded::new(&bytes, &mime_type));
        }
        let decode = move || Decoded::new(&bytes, &mime_type);
        match self.ahead.run(ahead::OWN_WORK, false, decode) {
            Some(incoming) => Err(incoming),
            None => Ok(None),
        }
    }
}

#[cfg(test)]
mod tests {
    use crate::layout::Size;
    use crate::navigation::{
        AppUrl, Browser, NavigationError, Resource, ResourceBundle, ResourceProvider,
        ResourceRequest, ResourceResponse,
    };
    use std::collections::BTreeMap;
    use std::rc::Rc;
    use std::sync::{Arc, Condvar, Mutex};
    use std::time::{Duration, Instant};

    const VIEW: Size = Size {
        width: 100.0,
        height: 100.0,
    };

    const RED: [u8; 4] = [255, 0, 0, 255];
    const BLUE: [u8; 4] = [0, 0, 255, 255];

    // a site whose every picture takes as long as its address says
    #[derive(Clone)]
    struct Site {
        page: String,
        asked: Arc<Mutex<Vec<String>>>,
        images: Option<Arc<(Mutex<bool>, Condvar)>>,
    }

    impl Site {
        fn new(page: &str) -> Self {
            Self {
                page: format!(
                    "<style>body {{ margin: 0 }}</style><script>let log = [];</script>{page}"
                ),
                asked: Arc::default(),
                images: None,
            }
        }

        fn open(&self) -> Browser {
            let resources = ResourceBundle::default();
            let mut browser = Browser::with_resource_provider(resources, Rc::new(self.clone()))
                .with_web_mode(true);
            browser
                .navigate("https://site.test/")
                .expect("the page should load");
            browser
        }
    }

    impl ResourceProvider for Site {
        fn provide(&self, _: &AppUrl) -> Result<Option<Resource>, NavigationError> {
            Ok(None)
        }

        fn shared(&self) -> Option<Arc<dyn ResourceProvider + Send + Sync>> {
            Some(Arc::new(self.clone()))
        }

        fn provide_response(
            &self,
            request: &ResourceRequest,
        ) -> Result<Option<ResourceResponse>, NavigationError> {
            let url = request.url().to_string();
            let path = request.url().path().to_string();
            let wait = url.split("ms=").nth(1).and_then(|ms| ms.parse().ok());
            self.asked.lock().unwrap().push(url);
            if path != "/"
                && let Some(images) = &self.images
            {
                let (ready, changed) = images.as_ref();
                let (released, _) = changed
                    .wait_timeout_while(ready.lock().unwrap(), Duration::from_secs(20), |open| {
                        !*open
                    })
                    .unwrap();
                if !*released {
                    return Ok(None);
                }
            }
            std::thread::sleep(Duration::from_millis(wait.unwrap_or(0)));
            let (status, body) = match path.as_str() {
                "/" => (200, self.page.clone().into_bytes()),
                "/red.png" => (200, png(RED)),
                "/blue.png" => (200, png(BLUE)),
                "/moving.gif" => (200, moving_gif()),
                "/drawn.svg" => (
                    200,
                    b"<svg xmlns='http://www.w3.org/2000/svg' width='7' height='5'></svg>".to_vec(),
                ),
                _ => (404, Vec::new()),
            };
            let mime_type = if path == "/" {
                "text/html"
            } else {
                "image/png"
            };
            ResourceResponse::new(status, mime_type, BTreeMap::new(), body).map(Some)
        }
    }

    fn png(color: [u8; 4]) -> Vec<u8> {
        crate::png::encode_png(30, 20, 4, &color.repeat(600))
    }

    // one pixel that is red and blue by turns
    fn moving_gif() -> Vec<u8> {
        let mut gif = b"GIF89a\x01\x00\x01\x00\x80\x00\x00\xff\x00\x00\x00\x00\xff".to_vec();
        for data in [0x44, 0x4c] {
            gif.extend(b"\x21\xf9\x04\x04\x05\x00\x00\x00");
            gif.extend(b"\x2c\x00\x00\x00\x00\x01\x00\x01\x00\x00\x02\x02");
            gif.extend([data, 0x01, 0x00]);
        }
        gif.push(0x3b);
        gif
    }

    fn settle(browser: &mut Browser, done: &str) {
        let started = Instant::now();
        while browser.evaluate_script(done).expect("a condition") != "true" {
            assert!(
                started.elapsed() < Duration::from_secs(20),
                "{done} never came true: {:?}",
                browser.evaluate_script("log.join()")
            );
            turn(browser);
        }
    }

    fn turn(browser: &mut Browser) {
        browser.pump().expect("the pump should run");
        browser.advance_time(1).expect("tasks should run");
        std::thread::sleep(Duration::from_millis(2));
    }

    fn pixel(browser: &Browser, x: usize, y: usize) -> [u8; 4] {
        let canvas = browser.paint(VIEW).expect("a frame");
        let start = y * canvas.bytes_per_row() + x * 4;
        canvas.rgba_pixels()[start..start + 4]
            .try_into()
            .expect("four channels")
    }

    #[test]
    fn a_page_goes_on_and_draws_while_its_pictures_are_on_their_way() {
        let mut site = Site::new(
            "<img id=pic src='/red.png' style='display: block'>\
             <img src='/red.png' style='display: block'>\
             <div style='width: 30px; height: 20px; background: url(/blue.png)'></div>\
             <script>pic.onload = () => log.push('picture ' + pic.naturalWidth);
             onload = () => log.push('page'); setTimeout(() => log.push('timer'), 1);</script>",
        );
        let images = Arc::new((Mutex::new(false), Condvar::new()));
        site.images = Some(images.clone());
        let mut browser = site.open();
        browser.layout(VIEW).expect("a layout");
        settle(&mut browser, "log.join() === 'timer' && !pic.complete");
        assert_ne!(pixel(&browser, 5, 5), RED);
        assert_ne!(pixel(&browser, 5, 45), BLUE);
        *images.0.lock().unwrap() = true;
        images.1.notify_all();
        settle(&mut browser, "log.join() === 'timer,picture 30,page'");
        let deadline = Instant::now() + Duration::from_secs(20);
        while pixel(&browser, 5, 45) != BLUE {
            assert!(Instant::now() < deadline, "the background never came");
            turn(&mut browser);
        }
        assert_eq!(pixel(&browser, 5, 5), RED);
        assert_eq!(pixel(&browser, 5, 25), RED);
        // each is asked for once, whoever shows it
        let asked = site.asked.lock().unwrap().clone();
        assert_eq!(asked.len(), 3, "{asked:?}");
    }

    #[test]
    fn a_shared_picture_reports_each_element_once_in_request_order() {
        let site = Site::new(
            "<script>
             const photos = [];
             for (let i = 0; i < 64; i++) {
               const photo = new Image();
               photo.onload = () => log.push(i);
               photo.src = '/red.png';
               photos.push(photo);
             }
             onload = () => log.push('page');
             </script>",
        );
        let mut browser = site.open();
        settle(&mut browser, "log.includes('page')");
        assert_eq!(
            browser
                .evaluate_script(
                    "log.length === 65 && log[64] === 'page' &&
                     photos.every((photo, i) => log[i] === i && photo.naturalWidth === 30)"
                )
                .unwrap(),
            "true"
        );
        assert_eq!(site.asked.lock().unwrap().len(), 2);
    }

    #[test]
    fn changing_one_source_keeps_the_other_elements_waiting_on_both_pictures() {
        let site = Site::new(
            "<script>
             const a = new Image(), b = new Image(), c = new Image();
             a.onload = () => log.push('a');
             b.onload = () => log.push('b');
             c.onload = () => log.push('c');
             a.src = '/red.png';
             b.src = '/red.png';
             c.src = '/drawn.svg';
             a.src = '/drawn.svg';
             onload = () => log.push('page');
             </script>",
        );
        let mut browser = site.open();
        settle(&mut browser, "log.includes('page')");
        assert_eq!(
            browser
                .evaluate_script("[a.naturalWidth, b.naturalWidth, c.naturalWidth].join()")
                .unwrap(),
            "7,30,7"
        );
        let log = browser.evaluate_script("log.join()").unwrap();
        assert!(matches!(log.as_str(), "b,c,a,page" | "c,a,b,page"), "{log}");
        assert_eq!(site.asked.lock().unwrap().len(), 3);
    }

    #[test]
    fn dropping_the_last_image_source_releases_the_page() {
        let site = Site::new(
            "<img id=pic src='/red.png?ms=500'><script>
              pic.onload = () => log.push('image');
              onload = () => log.push('page');
              setTimeout(() => { pic.removeAttribute('src'); log.push('removed'); }, 5);
             </script>",
        );
        let mut browser = site.open();
        browser.advance_time(10).unwrap();
        turn(&mut browser);
        assert_eq!(
            browser.evaluate_script("log.join()").unwrap(),
            "removed,page"
        );
    }

    #[test]
    fn a_picture_that_never_comes_reports_an_error_once() {
        let site = Site::new(
            "<img id=pic src='/none.png?ms=30'><script>
             pic.onerror = () => log.push('error');
             pic.decode().catch(e => log.push(e.name));
             onload = () => log.push('page');</script>",
        );
        let mut browser = site.open();
        settle(&mut browser, "log.includes('page')");
        let log = browser.evaluate_script("log.join()").unwrap();
        assert_eq!(log, "error,EncodingError,page");
        assert_eq!(browser.evaluate_script("pic.complete").unwrap(), "true");
    }

    #[test]
    fn a_source_set_again_reports_only_the_last_picture() {
        let site = Site::new(
            "<script>const pic = new Image();
             pic.onload = () => log.push(pic.currentSrc.split('/').pop());
             pic.src = '/red.png?ms=60'; pic.src = '/drawn.svg?ms=20';</script>",
        );
        let mut browser = site.open();
        settle(&mut browser, "log.length === 1");
        std::thread::sleep(Duration::from_millis(100));
        turn(&mut browser);
        turn(&mut browser);
        let log = browser.evaluate_script("log.join() + pic.width").unwrap();
        assert_eq!(log, "drawn.svg?ms=207");
    }

    #[test]
    fn a_marker_takes_the_size_of_its_picture_once_it_comes() {
        let site = Site::new(
            "<div id=box style='width: max-content'>\
             <style>#box::before { content: url(/red.png?ms=50) }</style></div>",
        );
        let mut browser = site.open();
        browser.layout(VIEW).expect("a layout");
        assert_eq!(browser.evaluate_script("box.offsetWidth").unwrap(), "0");
        settle(&mut browser, "box.offsetWidth === 30");
        assert_eq!(pixel(&browser, 5, 5), RED);
    }

    #[test]
    fn a_moving_picture_plays_once_it_comes() {
        let site = Site::new(
            "<img id=pic src='/moving.gif?ms=20' style='display: block; width: 10px; height: 10px'>",
        );
        let mut browser = site.open();
        settle(&mut browser, "pic.complete && pic.naturalWidth === 1");
        assert_eq!(pixel(&browser, 5, 5), RED);
        assert!(browser.has_active_animations());
        browser.advance_time(60).expect("time should pass");
        assert_eq!(pixel(&browser, 5, 5), BLUE);
    }
}
