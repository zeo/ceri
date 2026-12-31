// where a page stands with what the user must allow, and the PermissionStatus objects that
// hear of a change to it

use super::*;
use crate::bridge::Waker;
use crate::{PageAccess, PageFeature, Standing};
use std::sync::Arc;
use std::sync::mpsc::{Receiver, channel};

// how many statuses without a listener are kept up to date
const STATUSES: usize = 32;

#[derive(Default)]
pub(super) struct Access {
    pub(super) host: Option<Arc<dyn PageAccess>>,
    // the origin of the outermost page, in whose name the user is asked
    pub(super) origin: String,
    // what the pages around this one and its own policy leave it
    permitted: Vec<PageFeature>,
    seen: u64,
    statuses: Vec<(u32, object::ObjectHandle, PageFeature, &'static str)>,
}

impl Access {
    pub(super) fn trace(&self, tracer: &mut heap::Tracer) {
        for (_, status, ..) in &self.statuses {
            tracer.mark_object(status.clone());
        }
    }
}

pub(super) fn state_name(standing: Standing) -> &'static str {
    match standing {
        Standing::Granted => "granted",
        Standing::Denied => "denied",
        Standing::Prompt => "prompt",
    }
}

// runs on a thread of its own and wakes the page for the answer
pub(super) fn ask<T: Send + 'static>(
    waker: Option<Waker>,
    work: impl FnOnce() -> T + Send + 'static,
) -> Receiver<T> {
    let (answer, answered) = channel();
    // a thread that cannot start drops the sender, which reads as a failure
    let _ = std::thread::Builder::new()
        .name("ceri-page-access".to_string())
        .spawn(move || {
            let _ = answer.send(work());
            if let Some(waker) = waker {
                waker();
            }
        });
    answered
}

impl ScriptRuntime {
    pub(crate) fn set_page_access(
        &mut self,
        host: Option<Arc<dyn PageAccess>>,
        origin: String,
        permitted: Vec<PageFeature>,
    ) {
        if let Some((host, waker)) = host.as_ref().zip(self.socket_waker()) {
            host.watch(waker);
        }
        self.access = Access {
            seen: host.as_ref().map_or(0, |host| host.revision()),
            host,
            origin,
            permitted,
            statuses: Vec::new(),
        };
    }

    pub(super) fn standing(&self, feature: PageFeature) -> Standing {
        match &self.access.host {
            Some(host) if self.secure_context && self.access.permitted.contains(&feature) => {
                host.standing(feature, &self.access.origin)
            }
            _ => Standing::Denied,
        }
    }

    // an app's capabilities answer for its own pages, as tauri's do on desktop
    pub(super) fn standing_or_grant(&self, feature: PageFeature, command: &str) -> Standing {
        match &self.bridge {
            Some(state) if state.permits(command) => Standing::Granted,
            _ => self.standing(feature),
        }
    }

    pub(super) fn feature_state(&self, feature: PageFeature) -> &'static str {
        match feature {
            PageFeature::Microphone => self.microphone_permission(),
            PageFeature::Camera => self.camera_permission(),
            PageFeature::Location => state_name(self.standing(feature)),
            PageFeature::Notifications => match self.notice_permission() {
                "default" => "prompt",
                settled => settled,
            },
        }
    }

    pub(super) fn follow_status(
        &mut self,
        status: &object::ObjectHandle,
        feature: PageFeature,
        state: &'static str,
    ) {
        let object::ObjectClass::EventTarget(id) = status.borrow().class else {
            return;
        };
        let statuses = &mut self.access.statuses;
        if statuses.len() >= STATUSES {
            let (listeners, handlers) = (&self.event_listeners, &self.event_handlers);
            let unheard = |target: &ListenerTarget| {
                !listeners.contains_key(target) && !handlers.keys().any(|(of, _)| of == target)
            };
            let at = (statuses.iter())
                .position(|(id, ..)| unheard(&ListenerTarget::Object(*id)))
                .unwrap_or(0);
            statuses.remove(at);
        }
        statuses.push((id, status.clone(), feature, state));
    }

    pub(super) fn pump_page_access(&mut self) -> Result<(), ScriptError> {
        let Some(revision) = self.access.host.as_ref().map(|host| host.revision()) else {
            return Ok(());
        };
        if std::mem::replace(&mut self.access.seen, revision) == revision {
            return Ok(());
        }
        let mut changed = Vec::new();
        for index in 0..self.access.statuses.len() {
            let state = self.feature_state(self.access.statuses[index].2);
            let (id, status, _, shown) = &mut self.access.statuses[index];
            if std::mem::replace(shown, state) != state {
                (status.borrow_mut()).insert("state".to_string(), Value::String(state.into()));
                changed.push((*id, status.clone()));
            }
        }
        for (id, _status) in changed {
            let event = self.new_event("Event", "change".to_string(), false, false, false, true);
            self.dispatch(&event, ListenerTarget::Object(id))?;
        }
        Ok(())
    }
}

#[cfg(all(test, feature = "media"))]
mod tests {
    use super::*;
    use crate::navigation::{
        AppUrl, Browser, NavigationError, Resource, ResourceBundle, ResourceProvider,
        ResourceRequest, ResourceResponse,
    };
    use crate::{
        CameraFacing, CameraInfo, CameraInput, CameraPictures, CameraShape, Cameras, DeviceError,
        EngineHost, InputEvent, NoticeEvent, NoticeReport, OpenNotice, PageNotice, PagePosition,
        PositionError, PositionReport, Size,
    };
    use std::sync::atomic::{AtomicU64, AtomicUsize};

    const SITE: &str = "https://page.test/";

    // stands in for the user, the devices and the system's notifications
    #[derive(Default)]
    struct Room {
        standings: Mutex<HashMap<PageFeature, Standing>>,
        // what the user says to the next questions
        agrees: AtomicBool,
        asked: Mutex<Vec<String>>,
        revision: AtomicU64,
        waker: Mutex<Option<Waker>>,
        places: Mutex<Option<(bool, PositionReport)>>,
        locating: Arc<AtomicUsize>,
        notices: Mutex<Vec<(PageNotice, NoticeReport)>>,
        closed: Arc<AtomicUsize>,
        filmed: Mutex<Vec<(String, CameraShape)>>,
        pictures: Mutex<Option<CameraPictures>>,
        filming: Arc<AtomicUsize>,
    }

    struct InUse(Arc<AtomicUsize>);

    impl InUse {
        fn begin(count: &Arc<AtomicUsize>) -> Self {
            count.fetch_add(1, Ordering::SeqCst);
            Self(count.clone())
        }
    }

    impl Drop for InUse {
        fn drop(&mut self) {
            self.0.fetch_sub(1, Ordering::SeqCst);
        }
    }

    impl CameraInput for InUse {}

    struct Closes(Arc<AtomicUsize>);

    impl OpenNotice for Closes {
        fn close(&self) {
            self.0.fetch_add(1, Ordering::SeqCst);
        }
    }

    impl Room {
        fn settle(&self, feature: PageFeature, standing: Standing) {
            self.standings.lock().unwrap().insert(feature, standing);
            self.revision.fetch_add(1, Ordering::SeqCst);
            if let Some(waker) = &*self.waker.lock().unwrap() {
                waker();
            }
        }

        fn found(&self, latitude: f64) {
            let places = self.places.lock().unwrap();
            places.as_ref().unwrap().1(Ok(PagePosition {
                latitude,
                longitude: 4.5,
                accuracy: 30.0,
                time: dates::system_milliseconds(),
                ..PagePosition::default()
            }));
        }
    }

    impl PageAccess for Room {
        fn standing(&self, feature: PageFeature, _origin: &str) -> Standing {
            (self.standings.lock().unwrap().get(&feature).copied()).unwrap_or_default()
        }

        fn revision(&self) -> u64 {
            self.revision.load(Ordering::SeqCst)
        }

        fn watch(&self, waker: Waker) {
            *self.waker.lock().unwrap() = Some(waker);
        }

        fn ask(&self, features: &[PageFeature], origin: &str) -> bool {
            let names: Vec<_> = features.iter().map(|feature| feature.name()).collect();
            (self.asked.lock().unwrap()).push(format!("{origin} {}", names.join("+")));
            let agrees = self.agrees.load(Ordering::SeqCst);
            if agrees {
                for feature in features {
                    self.settle(*feature, Standing::Granted);
                }
            }
            agrees
        }

        fn locate(
            &self,
            precise: bool,
            _origin: &str,
            report: PositionReport,
        ) -> Box<dyn std::any::Any> {
            *self.places.lock().unwrap() = Some((precise, report));
            Box::new(InUse::begin(&self.locating))
        }

        fn notify(
            &self,
            notice: PageNotice,
            _origin: &str,
            report: NoticeReport,
        ) -> Box<dyn OpenNotice> {
            report(NoticeEvent::Shown);
            self.notices.lock().unwrap().push((notice, report));
            Box::new(Closes(self.closed.clone()))
        }
    }

    impl Cameras for Room {
        fn list(&self) -> Vec<CameraInfo> {
            [
                ("front", CameraFacing::User),
                ("back", CameraFacing::Environment),
            ]
            .map(|(name, facing)| CameraInfo {
                id: name.to_string(),
                name: format!("The {name}"),
                facing: Some(facing),
            })
            .into()
        }

        fn shapes(&self, _id: &str) -> Result<Vec<CameraShape>, DeviceError> {
            Ok([(1920, 1080, 30.0), (640, 480, 30.0), (1280, 720, 60.0)]
                .map(|(width, height, rate)| CameraShape {
                    width,
                    height,
                    rate,
                })
                .into())
        }

        fn open(
            &self,
            id: &str,
            shape: CameraShape,
            pictures: CameraPictures,
        ) -> Result<Box<dyn CameraInput>, DeviceError> {
            self.filmed.lock().unwrap().push((id.to_string(), shape));
            *self.pictures.lock().unwrap() = Some(pictures);
            Ok(Box::new(InUse::begin(&self.filming)))
        }
    }

    // an address, headers and a page
    type Served = (
        &'static str,
        Vec<(&'static str, &'static str)>,
        &'static str,
    );

    struct Web(Vec<Served>);

    impl ResourceProvider for Web {
        fn provide(&self, _: &AppUrl) -> Result<Option<Resource>, NavigationError> {
            Ok(None)
        }

        fn provide_response(
            &self,
            request: &ResourceRequest,
        ) -> Result<Option<ResourceResponse>, NavigationError> {
            let url = request.url().to_string();
            let Some((_, headers, body)) = self.0.iter().find(|(address, ..)| *address == url)
            else {
                return Ok(None);
            };
            let headers = (headers.iter())
                .map(|(name, value)| (name.to_string(), value.to_string()))
                .collect();
            ResourceResponse::new(200, "text/html", headers, body.as_bytes()).map(Some)
        }
    }

    struct Visit {
        host: EngineHost,
        room: Arc<Room>,
    }

    impl Visit {
        fn to(url: &str, pages: Vec<Served>) -> Self {
            let room = Arc::new(Room::default());
            let browser =
                Browser::with_resource_provider(ResourceBundle::default(), Rc::new(Web(pages)))
                    .with_web_mode(true)
                    .with_cameras(room.clone())
                    .with_page_access(room.clone());
            let size = Size {
                width: 200.0,
                height: 200.0,
            };
            let mut host = EngineHost::new(browser, size);
            host.navigate(url).expect("the page opens");
            Self { host, room }
        }

        fn page(body: &'static str) -> Self {
            Self::to(SITE, vec![(SITE, Vec::new(), body)])
        }

        fn read(&mut self, source: &str) -> String {
            self.host.evaluate(source).expect("the script runs")
        }

        // runs the page until an expression has this value
        fn until(&mut self, expression: &str, expected: &str) {
            let mut last = String::new();
            for _ in 0..400 {
                (self.host.input(InputEvent::AdvanceTime(5))).expect("time passes");
                last = self.read(expression);
                if last == expected {
                    return;
                }
                thread::sleep(std::time::Duration::from_millis(5));
            }
            panic!("{expression} is {last}, not {expected}");
        }

        fn asked(&self) -> Vec<String> {
            self.room.asked.lock().unwrap().clone()
        }

        fn press(&mut self) {
            self.host.browser_mut().set_pointer_button(0, true);
            self.host.browser_mut().set_pointer_button(0, false);
        }
    }

    const STATES: &str = "var states = ''; (async () => {
        for (const name of ['camera', 'microphone', 'geolocation', 'notifications'])
            states += (await navigator.permissions.query({ name })).state + ' ';
        states += Notification.permission;
    })()";

    #[test]
    fn a_page_hears_when_the_user_changes_what_it_may_do() {
        let mut visit = Visit::page("");
        visit.read(STATES);
        visit.until("states", "prompt denied prompt prompt default");
        visit.read(
            "var heard = [];
            navigator.permissions.query({ name: 'camera' }).then(status =>
                status.onchange = event => heard.push(event.type, status.state, event.target === status));
            navigator.permissions.query({ name: 'geolocation' }).then(status =>
                status.onchange = () => heard.push('no'))",
        );
        visit.room.settle(PageFeature::Camera, Standing::Granted);
        visit.until("heard.join()", "change,granted,true");
        visit.room.settle(PageFeature::Camera, Standing::Denied);
        visit.until("heard.join()", "change,granted,true,change,denied,true");
    }

    #[test]
    fn a_page_that_anyone_could_change_gets_nothing() {
        let page = ("http://page.test/", Vec::new(), "");
        let mut visit = Visit::to("http://page.test/", vec![page]);
        for feature in PageFeature::ALL {
            visit.room.settle(feature, Standing::Granted);
        }
        visit.read(STATES);
        visit.until("states", "denied denied denied denied denied");
        visit.read(
            "var code; navigator.geolocation.getCurrentPosition(() => code = 'found', e => code = e.code)",
        );
        visit.until("code", "1");
        assert_eq!(visit.read("typeof navigator.mediaDevices"), "undefined");
        assert_eq!(visit.asked(), Vec::<String>::new());
    }

    #[test]
    fn a_policy_and_the_allow_attribute_decide_what_a_frame_may_ask_for() {
        const INNER: &str = "<script>(async () => {
            const states = [];
            for (const name of ['camera', 'geolocation', 'notifications'])
                states.push((await navigator.permissions.query({ name })).state);
            const asked = await navigator.mediaDevices.getUserMedia({ video: true })
                .then(() => 'filmed', e => e.name);
            parent.postMessage(location.pathname + ' ' + states.join() + ' ' + asked, '*');
        })()</script>";
        let outer = "<script>var heard = []; onmessage = e => heard.push(e.data);</script>
            <iframe src='https://other.test/plain'></iframe>
            <iframe allow='camera; geolocation; notifications' src='https://other.test/allowed'></iframe>";
        let mut visit = Visit::to(
            SITE,
            vec![
                (
                    SITE,
                    vec![("permissions-policy", "geolocation=(self), usb=()")],
                    outer,
                ),
                ("https://other.test/plain", Vec::new(), INNER),
                ("https://other.test/allowed", Vec::new(), INNER),
            ],
        );
        visit.room.agrees.store(true, Ordering::SeqCst);
        visit.until(
            "heard.sort().join('|')",
            "/allowed prompt,denied,denied filmed|/plain denied,denied,denied NotAllowedError",
        );
        // in the name of the page around it
        assert_eq!(visit.asked(), ["https://page.test camera"]);
        let mut visit = Visit::to(
            SITE,
            vec![(
                SITE,
                vec![("permissions-policy", "camera=(), geolocation=*")],
                "",
            )],
        );
        visit.read(STATES);
        visit.until("states", "denied denied prompt prompt default");
    }

    #[test]
    fn a_camera_is_named_and_opened_once_the_user_agrees() {
        let mut visit = Visit::page("<video id=v autoplay muted></video>");
        visit.read(
            "var said = []; var stream;
            const media = navigator.mediaDevices;
            const list = async () => (await media.enumerateDevices())
                .map(d => [d.kind, d.label, d.deviceId.length].join(':')).join();
            const refused = wanted => media.getUserMedia({ video: wanted })
                .catch(e => said.push(e.name + (e.constraint ? ' ' + e.constraint : '')));
            (async () => {
                said.push(await list());
                await refused(true);
            })()",
        );
        visit.until("said.join('|')", "videoinput::0|NotAllowedError");
        assert_eq!(visit.asked(), ["https://page.test camera"]);
        assert_eq!(visit.room.filming.load(Ordering::SeqCst), 0);
        visit.room.agrees.store(true, Ordering::SeqCst);
        visit.read(
            "said = [];
            (async () => {
                stream = await media.getUserMedia({ video: { width: 1280, facingMode: 'environment' } });
                v.srcObject = stream;
                const [track] = stream.getVideoTracks();
                const { width, height, frameRate, facingMode } = track.getSettings();
                said.push(track.label, width, height, frameRate, facingMode, await list());
                await refused({ width: { min: 4000 } });
                await refused({ facingMode: { exact: 'left' } });
                await refused({ deviceId: { exact: 'gone' } });
                await track.applyConstraints({ height: { exact: 5 } }).catch(e => said.push(e.constraint));
                said.push(track.getConstraints().width, track.getCapabilities().width.max);
            })()",
        );
        visit.until(
            "said.join('|')",
            "The back|1280|720|60|environment|videoinput:The front:64,videoinput:The back:64|\
             OverconstrainedError width|OverconstrainedError facingMode|\
             OverconstrainedError deviceId|height|1280|1920",
        );
        assert_eq!(visit.asked().len(), 2);
        // nothing shows before the first picture, and then each one does
        assert_eq!(visit.read("v.readyState + ' ' + v.videoWidth"), "0 0");
        let pictures = visit.room.pictures.lock().unwrap().clone().unwrap();
        pictures.show(2, 1, &[255, 0, 0, 0, 255, 0, 0, 0]);
        visit.until(
            "v.readyState + ' ' + v.videoWidth + 'x' + v.videoHeight",
            "4 2x1",
        );
        visit.read(
            "var pixel = () => {
                const c = new OffscreenCanvas(1, 1).getContext('2d');
                c.drawImage(v, 0, 0, 1, 1);
                return c.getImageData(0, 0, 1, 1).data.join();
            }",
        );
        assert_eq!(visit.read("pixel()"), "0,0,255,255");
        pictures.show(2, 1, &[0, 0, 255, 0, 0, 0, 255, 0]);
        visit.until("pixel()", "255,0,0,255");
        visit.read("var copy = stream.clone(); stream.getTracks()[0].stop()");
        assert_eq!(visit.room.filming.load(Ordering::SeqCst), 1);
        visit.read("copy.getTracks()[0].onended = () => said = ['ended']");
        pictures.lose();
        visit.until("said.join()", "ended");
        assert_eq!(visit.room.filming.load(Ordering::SeqCst), 0);
    }

    #[test]
    fn a_camera_leaves_out_pictures_nobody_asked_for() {
        let mut visit = Visit::page("");
        visit.room.agrees.store(true, Ordering::SeqCst);
        visit.read(
            "var done = 0; (async () => {
                for (const wanted of [true, { frameRate: 15 }, { frameRate: { max: 10 }, width: 1900 }, { frameRate: { min: 50 } }])
                    await navigator.mediaDevices.getUserMedia({ video: wanted }), done++;
            })()",
        );
        visit.until("done", "4");
        let filmed: Vec<_> = (visit.room.filmed.lock().unwrap().iter())
            .map(|(_, shape)| (shape.width, shape.height, shape.rate))
            .collect();
        assert_eq!(
            filmed,
            [
                (640, 480, 30.0),
                (640, 480, 15.0),
                (1920, 1080, 10.0),
                (1280, 720, 60.0)
            ]
        );
    }

    #[test]
    fn a_position_is_reported_until_nobody_waits_for_one() {
        let mut visit = Visit::page("");
        visit.room.agrees.store(true, Ordering::SeqCst);
        visit.read(
            "var said = [];
            const tell = p => said.push(p instanceof GeolocationPosition ? p.coords.latitude : p.code);
            const id = navigator.geolocation.watchPosition(tell, tell, { enableHighAccuracy: true });
            navigator.geolocation.getCurrentPosition(tell, tell);",
        );
        let locating = visit.room.locating.clone();
        visit.until("navigator.geolocation instanceof Geolocation", "true");
        for _ in 0..200 {
            if locating.load(Ordering::SeqCst) == 1 {
                break;
            }
            visit.until("1", "1");
            thread::sleep(std::time::Duration::from_millis(5));
        }
        assert_eq!(visit.asked(), ["https://page.test geolocation"]);
        assert!(visit.room.places.lock().unwrap().as_ref().unwrap().0);
        visit.room.found(51.5);
        visit.until("said.join()", "51.5,51.5");
        visit.room.found(52.5);
        visit.until("said.join()", "51.5,51.5,52.5");
        // a known one will do where the page says so
        visit
            .read("navigator.geolocation.getCurrentPosition(tell, tell, { maximumAge: Infinity })");
        visit.until("said.join()", "51.5,51.5,52.5,52.5");
        (visit.room.places.lock().unwrap().as_ref().unwrap()).1(Err(PositionError::Unavailable));
        visit.until("said.join()", "51.5,51.5,52.5,52.5,2");
        assert_eq!(locating.load(Ordering::SeqCst), 1);
        visit.read("navigator.geolocation.clearWatch(id)");
        assert_eq!(locating.load(Ordering::SeqCst), 0);
        visit.read(
            "said = []; navigator.geolocation.getCurrentPosition(tell, tell, { timeout: 20 })",
        );
        visit.until("said.join()", "3");
        assert_eq!(locating.load(Ordering::SeqCst), 0);
        assert_eq!(
            visit.read(
                "try { navigator.geolocation.getCurrentPosition() } catch (e) { e.name + GeolocationPositionError.TIMEOUT }"
            ),
            "TypeError3"
        );
    }

    #[test]
    fn a_refused_position_says_so() {
        let mut visit = Visit::page("");
        visit.read(
            "var said; navigator.geolocation.watchPosition(() => {}, e => said = e.code + e.message)",
        );
        visit.until("said", "1User denied Geolocation");
        assert_eq!(visit.room.locating.load(Ordering::SeqCst), 0);
    }

    #[test]
    fn notices_are_asked_for_after_a_click_and_tell_what_became_of_them() {
        let mut visit = Visit::page("");
        visit.room.agrees.store(true, Ordering::SeqCst);
        visit.read("var said = []; Notification.requestPermission().then(p => said.push(p))");
        visit.until("said.join()", "default");
        assert_eq!(visit.asked(), Vec::<String>::new());
        visit.press();
        visit.read(
            "Notification.requestPermission(p => said.push('called ' + p)).then(p => said.push(p))",
        );
        visit.until("said.join()", "default,called granted,granted");
        visit.read(
            "said = [];
            var show = (title, options) => {
                const notice = new Notification(title, options);
                for (const name of ['show', 'click', 'close', 'error'])
                    notice['on' + name] = () => said.push(title + ' ' + name);
                return notice;
            };
            var first = show('one', { body: 'text', tag: 't', silent: true, requireInteraction: true });",
        );
        visit.until("said.join()", "one show");
        {
            let notices = visit.room.notices.lock().unwrap();
            let (notice, _) = &notices[0];
            assert_eq!(
                (notice.title.as_str(), notice.body.as_str()),
                ("one", "text")
            );
            assert!(notice.silent && notice.stays && !notice.renotify);
        }
        visit.read("show('two', { tag: 't' })");
        visit.until("said.sort().join()", "one close,one show,two show");
        visit.room.notices.lock().unwrap()[1].1(NoticeEvent::Clicked);
        visit.room.notices.lock().unwrap()[1].1(NoticeEvent::Closed);
        visit.until(
            "said.sort().join()",
            "one close,one show,two click,two close,two show",
        );
        visit.read("said = []; first = show('three')");
        visit.until("said.join()", "three show");
        visit.read("first.close()");
        visit.until("said.join()", "three show,three close");
        assert_eq!(visit.room.closed.load(Ordering::SeqCst), 1);
        visit
            .room
            .settle(PageFeature::Notifications, Standing::Denied);
        visit.read("said = []; show('four')");
        visit.until("said.join()", "four error");
        assert_eq!(visit.room.notices.lock().unwrap().len(), 3);
    }
}
