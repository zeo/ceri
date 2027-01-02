// scrolling goes on while the page keeps its thread: script and layout stop here every so often,
// and once a frame is due the last one is drawn again further along its scroll

use super::*;
use crate::navigation::{LastFrame, Scrolled};
use std::cell::Cell;

thread_local! {
    static OPEN: Cell<bool> = const { Cell::new(false) };
    static TURN: RefCell<Option<Rc<Between>>> = const { RefCell::new(None) };
}

// called where the page's own work can be left for a moment, with nothing borrowed that
// painting needs
#[inline]
pub(crate) fn pause() {
    if OPEN.get() {
        take_turn();
    }
}

#[cold]
#[inline(never)]
fn take_turn() {
    let Some(between) = TURN.with_borrow(Clone::clone) else {
        return;
    };
    if Instant::now() >= between.due.get() {
        OPEN.set(false);
        between.turn();
        OPEN.set(true);
    }
}

// what a hand does that the page has yet to answer, which goes ahead of its own tasks
pub(crate) fn input_waits() -> Option<u64> {
    TURN.with_borrow(Clone::clone)?.input_waits()
}

// what the worker's loop knows and the turns go on with
#[derive(Default)]
pub(super) struct Held {
    pub(super) scroll: Option<SmoothScroll>,
    // renders asked for that have no frame yet, and whether the window was told of a new one
    pub(super) deferred: VecDeque<u64>,
    pub(super) announced: bool,
    pub(super) last_frame: Option<Instant>,
    // how far each scroller went meanwhile, which the page has yet to hear of
    pub(super) moved: BTreeMap<crate::dom::NodeId, (f32, f32)>,
    // the queued wheels whose way is already in the scroll
    pub(super) taken: HashSet<u64>,
    pub(super) wheel_run: Option<WheelRun>,
    pub(super) beat: Beat,
    // the input the loop has in hand that the page has to answer after this work
    pub(super) input_next: Option<u64>,
}

pub(super) struct Between {
    commands: Rc<Receiver<EngineWorkerCommand>>,
    queued: Rc<RefCell<VecDeque<EngineWorkerCommand>>>,
    send: Box<dyn Fn(EngineWorkerEvent) -> bool>,
    due: Cell<Instant>,
    held: RefCell<Held>,
    // the last frame, and what goes with its pixels
    shown: RefCell<Option<(LastFrame, Frame)>>,
}

impl Between {
    pub(super) fn new(
        commands: Rc<Receiver<EngineWorkerCommand>>,
        queued: Rc<RefCell<VecDeque<EngineWorkerCommand>>>,
        send: Box<dyn Fn(EngineWorkerEvent) -> bool>,
    ) -> Rc<Self> {
        Rc::new(Self {
            commands,
            queued,
            send,
            due: Cell::new(Instant::now()),
            held: RefCell::default(),
            shown: RefCell::default(),
        })
    }

    // the page works from here until the guard goes, and scrolling takes its turns in between,
    // the first of them no sooner than after `patience`
    pub(super) fn open(
        self: &Rc<Self>,
        shown: Option<(LastFrame, Frame)>,
        held: Held,
        patience: Duration,
    ) -> Opened {
        let interval = shown.as_ref().map(|(last, _)| last.interval);
        let now = Instant::now();
        let since = held.last_frame.unwrap_or(now);
        self.due
            .set((since + interval.unwrap_or_default()).max(now + patience));
        self.shown.replace(shown);
        self.held.replace(held);
        if interval.is_some() {
            TURN.set(Some(self.clone()));
            OPEN.set(true);
        }
        Opened(self.clone())
    }

    fn turn(&self) {
        let mut shown = self.shown.borrow_mut();
        let Some((last, frame)) = &mut *shown else {
            return;
        };
        let mut held = self.held.borrow_mut();
        self.hear(last, &mut held);
        self.take_wheels(last, &mut held);
        // a frame no scroll is behind can wait for the page
        let now = Instant::now();
        // the display asks by itself for the frame after one it took
        let asked_soon = held.beat.goes_on(last.interval);
        self.due.set(match asked_soon {
            true => now + last.interval * 3 / 4,
            false => now + last.interval,
        });
        let Some(mut scroll) = held.scroll else {
            return;
        };
        let asked = held.deferred.pop_front().or_else(|| self.take_render());
        let Some(request_id) = asked else {
            if !held.announced && !asked_soon {
                held.announced = (self.send)(EngineWorkerEvent::Invalidated);
            }
            self.due.set(now + Duration::from_millis(1));
            return;
        };
        held.beat.step_due = false;
        let step = scroll.take_step(scroll.since_last_step(), last.scale);
        let (moved, canvas) = match last.scroll(scroll.node, step) {
            Scrolled::By(moved, canvas) => (moved, canvas),
            ended => {
                held.deferred.push_front(request_id);
                if matches!(ended, Scrolled::AtEnd) {
                    held.scroll = None;
                } else {
                    // the page draws it, however long that takes
                    self.due.set(now + Duration::from_secs(3600));
                }
                return;
            }
        };
        let way = held.moved.entry(scroll.node).or_default();
        *way = (way.0 + moved.0, way.1 + moved.1);
        held.scroll = (!scroll.is_done()).then_some(scroll);
        held.announced = false;
        held.last_frame = Some(now);
        frame.sequence += 1;
        let result = Ok(Some(Frame {
            canvas,
            ..frame.clone()
        }));
        (self.send)(EngineWorkerEvent::Frame { request_id, result });
    }

    fn hear(&self, last: &LastFrame, held: &mut Held) {
        while let Ok(command) = self.commands.try_recv() {
            match command {
                // queued, each would have a turn of the page to itself after this work
                EngineWorkerCommand::Taken => {
                    held.beat.came(last.interval, &mut held.last_frame);
                }
                command => self.queued.borrow_mut().push_back(command),
            }
        }
    }

    fn input_waits(&self) -> Option<u64> {
        let shown = self.shown.borrow();
        let mut held = self.held.borrow_mut();
        if let Some((last, _)) = &*shown {
            self.hear(last, &mut held);
        }
        let waits = |command: &EngineWorkerCommand| needs_the_page(command, held.wheel_run);
        (held.input_next).or_else(|| self.queued.borrow().iter().find_map(waits))
    }

    // the wheels that wait behind nothing that moves the page itself. what the browser asks of
    // the page can wait for its scripts, and has no place among what a hand does
    fn take_wheels(&self, last: &LastFrame, held: &mut Held) {
        for command in self.queued.borrow().iter() {
            match command {
                EngineWorkerCommand::Render { .. }
                | EngineWorkerCommand::Taken
                | EngineWorkerCommand::Wake
                | EngineWorkerCommand::SetUserCss { .. }
                | EngineWorkerCommand::Evaluate { .. }
                | EngineWorkerCommand::Inject { .. }
                | EngineWorkerCommand::QueryMetrics { .. }
                | EngineWorkerCommand::QueryDom { .. }
                | EngineWorkerCommand::InspectNode { .. }
                | EngineWorkerCommand::WatchLogins
                | EngineWorkerCommand::WatchNames
                | EngineWorkerCommand::TrimMemory
                | EngineWorkerCommand::Redraw
                | EngineWorkerCommand::Sheets(_) => {}
                command if is_pointer_move(command) => {}
                EngineWorkerCommand::Input {
                    request_id,
                    event:
                        InputEvent::SmoothScroll {
                            x,
                            y,
                            delta_x,
                            delta_y,
                        },
                    queued_at,
                } if delta_x.is_finite() && delta_y.is_finite() => {
                    if held.taken.contains(request_id) {
                        continue;
                    }
                    let place = (*x, *y);
                    let run = WheelRun::that_goes_on(held.wheel_run, *queued_at, place);
                    if run.is_none() && last.wheel_waits(place) {
                        return;
                    }
                    if let Some(scroll) = &mut held.scroll {
                        scroll.add(*delta_x, *delta_y);
                    } else if let Some(node) = run.and_then(|run| run.node) {
                        held.scroll = Some(SmoothScroll::new(node, *delta_x, *delta_y));
                    } else if let Some((node, x, y)) = last.scroller_at(place, (*delta_x, *delta_y))
                    {
                        held.scroll = Some(SmoothScroll::new(node, x, y));
                    } else {
                        return;
                    }
                    held.wheel_run = Some(WheelRun::after(run, *queued_at, place, held.scroll));
                    held.taken.insert(*request_id);
                }
                _ => return,
            }
        }
    }

    fn take_render(&self) -> Option<u64> {
        let mut queued = self.queued.borrow_mut();
        let at = queued
            .iter()
            .position(|command| matches!(command, EngineWorkerCommand::Render { .. }))?;
        match queued.remove(at)? {
            EngineWorkerCommand::Render { request_id } => Some(request_id),
            _ => None,
        }
    }
}

pub(super) struct Opened(Rc<Between>);

impl Opened {
    pub(super) fn scrolls(&self) -> bool {
        let held = self.0.held.borrow();
        held.scroll.is_some() || !held.moved.is_empty()
    }

    // what the turns made of what they were given, and the number of the last frame shown
    pub(super) fn close(self) -> (Held, Option<u64>) {
        let shown = self.0.shown.take();
        (self.0.held.take(), shown.map(|(_, frame)| frame.sequence))
    }
}

impl Drop for Opened {
    fn drop(&mut self) {
        OPEN.set(false);
        TURN.set(None);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::navigation::ResourceBundle;

    const VIEW: Size = Size {
        width: 200.0,
        height: 200.0,
    };

    struct Work(Arc<AtomicBool>);

    impl crate::navigation::ScriptDialogs for Work {
        fn alert(&self, _: &str, _: &str) {}

        // stay in the script until a turn has either finished scrolling or left the wheel for the page
        fn confirm(&self, _: &str, _: &str) -> bool {
            self.0.store(true, Ordering::Release);
            TURN.with_borrow(|turn| {
                let turn = turn.as_ref().expect("a turn during the script");
                turn.held.borrow().scroll.is_none()
                    && turn
                        .queued
                        .borrow()
                        .iter()
                        .any(|command| matches!(command, EngineWorkerCommand::Input { .. }))
            })
        }

        fn prompt(&self, _: &str, _: &str, _: &str) -> Option<String> {
            None
        }
    }

    struct Window {
        worker: EngineWorker,
        busy: Arc<AtomicBool>,
        frames: Vec<Frame>,
        before_input: Option<usize>,
        answers: Vec<String>,
    }

    impl Window {
        fn open(page: &str) -> Self {
            let mut resources = ResourceBundle::default();
            resources.insert("/", "text/html", page).expect("a page");
            let busy = Arc::new(AtomicBool::new(false));
            let work = Work(busy.clone());
            let page = move || Ok(Browser::new(resources).with_script_dialogs(Rc::new(work)));
            let mut worker =
                EngineWorker::spawn_live(VIEW, page, Arc::new(|| {})).expect("a worker");
            worker
                .navigate("https://app.ceri.invalid/")
                .expect("navigate");
            worker.render().expect("render");
            let mut window = Self {
                worker,
                busy,
                frames: Vec::new(),
                before_input: None,
                answers: Vec::new(),
            };
            window.look_until(|window| !window.frames.is_empty());
            window
        }

        fn look(&mut self) {
            for event in self.worker.poll() {
                match event {
                    EngineWorkerEvent::Invalidated => {
                        self.worker.render().expect("render");
                    }
                    EngineWorkerEvent::Frame {
                        result: Ok(Some(frame)),
                        ..
                    } => self.frames.push(frame),
                    EngineWorkerEvent::Input { result, .. } => {
                        result.expect("wheel");
                        self.before_input = Some(self.frames.len());
                    }
                    EngineWorkerEvent::Evaluated { result, .. } => {
                        self.answers.push(result.expect("an answer"));
                    }
                    EngineWorkerEvent::Failed(error) => panic!("{error}"),
                    _ => {}
                }
            }
            thread::sleep(Duration::from_millis(1));
        }

        fn look_until(&mut self, done: impl Fn(&Self) -> bool) {
            let started = Instant::now();
            while !done(self) {
                assert!(started.elapsed() < Duration::from_secs(20), "it never came");
                self.look();
            }
        }

        fn ask(&mut self, script: &str) -> String {
            self.answers.clear();
            self.worker.evaluate(script).expect("evaluate");
            self.look_until(|window| !window.answers.is_empty());
            self.answers.remove(0)
        }

        fn wheel(&mut self, delta_y: f32) {
            let wheel = InputEvent::SmoothScroll {
                x: 50.0,
                y: 150.0,
                delta_x: 0.0,
                delta_y,
            };
            self.worker.input(wheel).expect("a wheel");
        }

        // a timer can repaint the same pixels before the worker answers the wheel
        fn scroll_a_busy_page(&mut self) -> Vec<Frame> {
            self.ask("setTimeout(work, 1); ''");
            self.look_until(|window| window.busy.load(Ordering::Acquire));
            let before = self.frames.pop().expect("initial frame");
            self.frames.clear();
            self.before_input = None;
            self.wheel(100.0);
            self.worker.render().expect("first scroll frame");
            self.look_until(|window| window.before_input.is_some());
            let count = self.before_input.expect("wheel answered");
            self.frames
                .drain(..count)
                .filter(|frame| frame.canvas.rgba_pixels() != before.canvas.rgba_pixels())
                .collect()
        }
    }

    fn row_color(frame: &Frame, y: usize) -> [u8; 3] {
        let at = y * frame.canvas.bytes_per_row() + 5 * 4;
        frame.canvas.rgba_pixels()[at..at + 3]
            .try_into()
            .expect("three channels")
    }

    // a hundred rows, each of its own colour, under a bar that stays
    fn rows(rest: &str) -> String {
        format!(
            "<style>body {{ margin: 0 }} p {{ height: 20px; margin: 0 }}
             #bar {{ position: sticky; top: 0; height: 30px; background: rgb(9, 9, 9) }}</style>
             <div id=bar></div><script>
             for (let row = 0; row < 100; row++) {{
                 const line = document.createElement('p');
                 line.style.background = `rgb(${{row}}, 200, 100)`;
                 document.body.append(line);
             }}
             const log = [];
             onscroll = () => log.push('scroll');
             function work() {{
                 const from = scrollY;
                 while (!confirm('finished')) bar.offsetWidth;
                 log.push('moved ' + (scrollY - from));
             }}
             {rest}</script>"
        )
    }

    #[test]
    fn a_page_scrolls_on_while_its_script_runs() {
        let mut window = Window::open(&rows("addEventListener('wheel', () => log.push('wheel'));"));
        let frames = window.scroll_a_busy_page();
        assert!(frames.len() > 1, "{} frames", frames.len());
        let last = frames.last().expect("a frame");
        // the rows went up by 100 px, and the bar stayed
        assert_eq!(row_color(last, 10), [9, 9, 9]);
        assert_eq!(row_color(last, 35), [5, 200, 100]);
        assert_eq!(row_color(last, 199), [13, 200, 100]);
        // the page finds itself scrolled once it is done, and hears of the wheel then
        let started = Instant::now();
        while window.ask("String(log.length > 2 && scrollY)") != "100" {
            assert!(started.elapsed() < Duration::from_secs(20));
        }
        assert_eq!(
            window.ask("[log[0], [...log].sort().at(-1), scrollY].join()"),
            "moved 0,wheel,100"
        );
        window.look_until(|window| !window.frames.is_empty());
        let last = window.frames.last().expect("a frame");
        assert_eq!(row_color(last, 35), [5, 200, 100]);
        window.worker.shutdown();
    }

    #[test]
    fn a_page_is_asked_first_only_where_it_may_call_off_the_wheel() {
        // the pointer is over the seventh row
        for (listener, asked) in [
            ("row(7).addEventListener('wheel', refuse)", true),
            ("row(7).onwheel = refuse", true),
            (
                "addEventListener('wheel', refuse, { passive: false })",
                true,
            ),
            ("row(1).addEventListener('wheel', refuse)", false),
            ("onwheel = refuse", false),
        ] {
            let mut window = Window::open(&rows(&format!(
                "const row = at => document.querySelectorAll('p')[at - 1];
                 function refuse(event) {{ event.preventDefault() }} {listener};"
            )));
            let frames = window.scroll_a_busy_page();
            assert_eq!(frames.is_empty(), asked, "{listener}");
            assert_eq!(window.ask("scrollY === 0"), asked.to_string(), "{listener}");
            window.worker.shutdown();
        }
    }

    #[test]
    fn only_the_first_turn_of_a_wheel_asks_the_page() {
        let mut window = Window::open(&rows(
            "const turns = [];
             addEventListener('wheel', event => {
                 turns.push([event.cancelable, event.deltaY]);
                 if (!scrollY && event.deltaY < 0) event.preventDefault();
             }, { passive: false });",
        ));
        // one that is called off is no beginning
        window.wheel(-10.0);
        window.wheel(-10.0);
        window.look_until(|window| window.before_input.is_some());
        let started = Instant::now();
        while window.ask("String(turns.reduce((sum, [asks, way]) => sum + asks * way, 0))") != "-20"
        {
            assert!(started.elapsed() < Duration::from_secs(20));
        }
        window.ask("turns.length = 0; ''");
        window.wheel(60.0);
        window.look_until(|window| window.frames.len() > 1);
        // the page is asked once, scrolls on while it is busy, and hears of the rest in one
        window.ask("setTimeout(work, 1); ''");
        window.look_until(|window| window.busy.load(Ordering::Acquire));
        let before = window.frames.pop().expect("a frame");
        window.frames.clear();
        for _ in 0..4 {
            window.wheel(30.0);
        }
        window.worker.render().expect("a frame");
        // a slow machine may draw the whole way in one
        let moved = |frame: &Frame| frame.canvas.rgba_pixels() != before.canvas.rgba_pixels();
        window.look_until(|window| window.frames.iter().any(moved));
        let started = Instant::now();
        while window.ask("String(scrollY)") != "180" {
            assert!(started.elapsed() < Duration::from_secs(20));
        }
        assert_eq!(
            window.ask("JSON.stringify([turns[0], turns.slice(1).some(([asks]) => asks)])"),
            "[[true,60],false]"
        );
        assert_eq!(
            window.ask("String(turns.reduce((sum, [, way]) => sum + way, 0))"),
            "180"
        );
        assert!(window.ask("String(turns.length)").parse::<usize>().unwrap() < 5);
        window.worker.shutdown();
    }

    #[test]
    fn a_key_goes_ahead_of_the_timers_that_are_due() {
        let mut window = Window::open(
            "<body>ready<script>
                const log = [];
                addEventListener('keydown', () => log.push('key'));
                function start() {
                    setTimeout(() => { while (!confirm('')); log.push('busy'); });
                    for (const name of ['first', 'second']) setTimeout(() => log.push(name));
                }
             </script>",
        );
        window.ask("start(); ''");
        window.look_until(|window| window.busy.load(Ordering::Acquire));
        // a frame that was asked for before is no reason to let them run
        window.worker.render().expect("a frame");
        let key = InputEvent::KeyDown { key: "a".into() };
        window.worker.input(key).expect("a key");
        let started = Instant::now();
        while window.ask("String(log.length)") != "4" {
            assert!(started.elapsed() < Duration::from_secs(20));
        }
        assert_eq!(window.ask("log.join()"), "busy,key,first,second");
        window.worker.shutdown();
    }

    #[test]
    fn a_wheel_goes_on_in_what_it_began_to_scroll() {
        let mut window = Window::open(&rows(
            "const box = document.createElement('div');
             box.style = 'height: 90px; overflow: auto; background: teal';
             box.innerHTML = '<div style=\"height: 900px\"></div>';
             document.querySelectorAll('p')[9].after(box);",
        ));
        // the box comes to be under the pointer
        for _ in 0..5 {
            window.wheel(20.0);
        }
        let started = Instant::now();
        while window.ask("String(scrollY)") != "100" {
            assert!(started.elapsed() < Duration::from_secs(20));
            window.look();
        }
        assert_eq!(
            window.ask("String(document.elementFromPoint(50, 150) === box.firstChild)"),
            "true"
        );
        window.wheel(20.0);
        let started = Instant::now();
        while window.ask("String(scrollY)") != "120" {
            assert!(started.elapsed() < Duration::from_secs(20));
            window.look();
        }
        assert_eq!(window.ask("String(box.scrollTop)"), "0");
        thread::sleep(WheelRun::PAUSE);
        window.wheel(20.0);
        let started = Instant::now();
        while window.ask("String(box.scrollTop)") != "20" {
            assert!(started.elapsed() < Duration::from_secs(20));
            window.look();
        }
        assert_eq!(window.ask("String(scrollY)"), "120");
        window.worker.shutdown();
    }

    #[test]
    fn a_listener_on_the_whole_page_does_not_hold_a_wheel_unless_it_says_so() {
        for (listener, refused) in [
            ("addEventListener('wheel', refuse)", false),
            ("document.addEventListener('wheel', refuse)", false),
            ("document.body.addEventListener('wheel', refuse, {})", false),
            ("document.body.onwheel = refuse", false),
            ("document.querySelector('p').onwheel = refuse", true),
            (
                "addEventListener('wheel', refuse, { passive: false })",
                true,
            ),
            (
                "document.querySelector('p').addEventListener('wheel', refuse)",
                true,
            ),
        ] {
            let mut resources = ResourceBundle::default();
            let page = rows(&format!(
                "function refuse(e) {{ e.preventDefault() }} {listener};"
            ));
            resources.insert("/", "text/html", page).expect("a page");
            let mut browser = Browser::new(resources);
            browser
                .navigate("https://app.ceri.invalid/")
                .expect("navigate");
            let (_, prevented) = browser
                .wheel_at(VIEW, (50.0, 35.0), (0.0, 10.0), true)
                .expect("wheel");
            assert_eq!(prevented, refused, "{listener}");
        }
    }
}
