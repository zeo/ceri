// follows the login forms of a live page for a host that keeps logins

use super::{EngineHost, InputEvent, PointerButton};
use crate::NavigationError;
use crate::navigation::{FormPress, LoginStamp};
use crate::script::LoginFieldKind;
use std::time::{Duration, Instant};

// how long a page may take to show that a login was right
const SETTLES_WITHIN: Duration = Duration::from_secs(20);
// a page that keeps changing is looked over this often
const LOOKS_AGAIN: Duration = Duration::from_millis(250);

#[derive(Clone, Debug, PartialEq)]
pub struct LoginField {
    pub kind: LoginFieldKind,
    // left, top, width and height in the viewport
    pub area: [f32; 4],
    // the name so far, or a star for each letter of a password
    pub typed: String,
}

#[derive(Clone, PartialEq, Eq)]
pub enum LoginSent {
    // the user sent a form off with this in it
    Sent { name: String, password: String },
    // the page asks for no password any more, so what was sent last was right
    Left,
}

impl std::fmt::Debug for LoginSent {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str(match self {
            Self::Sent { .. } => "Sent",
            Self::Left => "Left",
        })
    }
}

#[derive(Clone, Debug, PartialEq)]
pub enum LoginEvent {
    // the field of a login that has the focus, none once it has lost it. the same one again when
    // the user presses it once more
    Field(Option<LoginField>),
    Form(LoginSent),
}

#[derive(Clone, PartialEq, Eq)]
pub struct LoginFill {
    // the page has to be of this origin when it is filled in
    pub origin: String,
    pub name: String,
    pub password: String,
    // made up just now, for a page that asks for a new one
    pub new: bool,
    // waits for the page to show an empty form, and leaves it be if something is typed there
    pub on_sight: bool,
}

impl std::fmt::Debug for LoginFill {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(formatter, "LoginFill({})", self.origin)
    }
}

#[derive(Default)]
pub(super) struct LoginWatch {
    seen: Option<LoginStamp>,
    kind: Option<LoginFieldKind>,
    told: Option<LoginField>,
    // the document a password was typed or filled in on, whose buttons may send it
    used_on: Option<u64>,
    sent_at: Option<Instant>,
    looked_at: Option<(LoginStamp, Instant)>,
    // waits for a form on the document that it came for, and goes with it
    fill: Option<(LoginFill, Option<u64>)>,
    events: Vec<LoginEvent>,
}

impl EngineHost {
    pub(super) fn watch_logins(&mut self) {
        self.logins.get_or_insert_default();
    }

    pub(super) fn fill_login(&mut self, fill: LoginFill) -> Result<(), NavigationError> {
        let Some(watch) = &mut self.logins else {
            return Ok(());
        };
        if fill.on_sight {
            watch.fill = Some((fill, self.browser.document_id()));
            watch.looked_at = None;
            return Ok(());
        }
        self.fill_in(&fill).map(drop)
    }

    fn fill_in(&mut self, fill: &LoginFill) -> Result<bool, NavigationError> {
        let at = self.browser.current_url();
        if at.is_none_or(|url| url.origin() != fill.origin) || !self.browser.has_own_origin() {
            return Ok(false);
        }
        let filled = match fill.on_sight {
            true => (self.browser).fill_login_on_sight(&fill.name, &fill.password)?,
            false => (self.browser).fill_login(&fill.name, &fill.password, fill.new)?,
        };
        if filled && let Some(watch) = &mut self.logins {
            watch.used_on = self.browser.document_id();
            self.dirty = true;
        }
        Ok(filled)
    }

    // called before the page hears of the event, as it may clear its fields when it does
    pub(super) fn notice_login(&mut self, event: &InputEvent) {
        let sends = match event {
            InputEvent::Key {
                key, pressed: true, ..
            }
            | InputEvent::KeyDown { key } => key == "Enter",
            InputEvent::PointerUp {
                button: PointerButton::Primary,
                ..
            } => true,
            _ => false,
        };
        let Some(watch) = self.logins.as_mut().filter(|_| sends) else {
            return;
        };
        if let InputEvent::PointerUp { x, y, .. } = event {
            watch.told.take_if(|told| {
                let [left, top, width, height] = told.area;
                (left..left + width).contains(x) && (top..top + height).contains(y)
            });
        }
        if watch.used_on.is_none() || watch.used_on != self.browser.document_id() {
            return;
        }
        if matches!(event, InputEvent::PointerUp { .. }) {
            match self.browser.press_on_form() {
                FormPress::MaySend => {}
                FormPress::Stays => return,
                FormPress::Leaves => return self.leave_login(),
            }
        }
        let Some((name, password)) = self.browser.typed_login() else {
            return;
        };
        let sent = LoginEvent::Form(LoginSent::Sent { name, password });
        if !watch.events.contains(&sent) {
            watch.events.push(sent);
        }
        watch.sent_at = Some(Instant::now());
        watch.looked_at = None;
    }

    // the user goes on without the form, whatever was typed there
    pub(super) fn leave_login(&mut self) {
        if let Some(watch) = &mut self.logins {
            watch.sent_at = None;
        }
    }

    // when a page that changed since it was looked over gets another look
    pub(super) fn logins_wait(&self) -> Option<Duration> {
        let watch = self.logins.as_ref()?;
        let (seen, at) = watch.looked_at?;
        let waits = watch.sent_at.is_some() || watch.fill.is_some();
        let stamp = self.browser.login_stamp().filter(|_| waits)?;
        let changed = (seen.document, seen.structure) != (stamp.document, stamp.structure);
        changed.then(|| LOOKS_AGAIN.saturating_sub(at.elapsed()))
    }

    pub(super) fn take_login_events(&mut self) -> Vec<LoginEvent> {
        let Some(mut watch) = self.logins.take() else {
            return Vec::new();
        };
        let document = self.browser.document_id();
        watch.fill.take_if(|(_, came_for)| *came_for != document);
        self.follow_focus(&mut watch);
        let changed = self.look_over(&mut watch);
        let events = std::mem::take(&mut watch.events);
        let fill = watch.fill.take_if(|_| changed);
        self.logins = Some(watch);
        if let Some((fill, came_for)) = fill
            && !self.fill_in(&fill).unwrap_or(true)
            && let Some(watch) = &mut self.logins
        {
            watch.fill = Some((fill, came_for));
        }
        events
    }

    fn follow_focus(&mut self, watch: &mut LoginWatch) {
        let stamp = self.browser.login_stamp();
        if stamp != watch.seen {
            let moved = watch.seen.map(|seen| (seen.document, seen.focused))
                != stamp.map(|stamp| (stamp.document, stamp.focused));
            if moved && watch.told.take().is_some() {
                watch.events.push(LoginEvent::Field(None));
            }
            // the fields around the one in use may have changed what it is for
            if moved || watch.kind.is_some() {
                watch.kind = stamp
                    .and_then(|stamp| stamp.focused)
                    .and_then(|_| self.browser.login_focus());
            }
            watch.seen = stamp;
            if matches!(
                watch.kind,
                Some(LoginFieldKind::Password | LoginFieldKind::NewPassword)
            ) {
                watch.used_on = stamp.map(|stamp| stamp.document);
            }
        }
        let field = watch.kind.and_then(|kind| {
            let area = self.browser.focused_ime_cursor_rect(self.viewport)?;
            // one that is scrolled out of sight is held at the edge without a size
            (area[2] > 1.0 && area[3] > 1.0).then(|| LoginField {
                kind,
                area,
                typed: self.browser.typed_in_login_field(kind),
            })
        });
        if field != watch.told {
            watch.told = field.clone();
            watch.events.push(LoginEvent::Field(field));
        }
    }

    // sees if the page still asks for a password, once in a while as it changes. false when there
    // was no need to
    fn look_over(&mut self, watch: &mut LoginWatch) -> bool {
        let waits = watch.sent_at.is_some() || watch.fill.is_some();
        let Some(stamp) = self.browser.login_stamp().filter(|_| waits) else {
            return false;
        };
        if self.browser.is_unfinished() {
            return false;
        }
        let same = watch.looked_at.is_some_and(|(seen, at)| {
            (seen.document, seen.structure) == (stamp.document, stamp.structure)
                || at.elapsed() < LOOKS_AGAIN
        });
        if same {
            return false;
        }
        watch.looked_at = Some((stamp, Instant::now()));
        if let Some(sent_at) = watch.sent_at {
            if !self.browser.asks_for_password() {
                watch.sent_at = None;
                watch.events.push(LoginEvent::Form(LoginSent::Left));
            } else if sent_at.elapsed() > SETTLES_WITHIN {
                watch.sent_at = None;
            }
        }
        true
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{Browser, ResourceBundle, Size};

    const FORM: &str = "<form action=/in><input id=n style='display:block;height:40px'>
        <input id=p type=password style='display:block;height:40px'><button id=b style='display:block;height:40px'>In</button></form>
        <a href=/lost style='display:block;height:40px'>Forgot it?</a><p id=more></p>";

    fn host(page: &str) -> EngineHost {
        let mut resources = ResourceBundle::default();
        for (path, html) in [
            ("/index.html", page),
            ("/in", "<p>Hello"),
            ("/lost", "<p>Oh"),
        ] {
            resources
                .insert(
                    path,
                    "text/html",
                    format!("<style>* {{ box-sizing: border-box; margin: 0 }}</style>{html}"),
                )
                .expect("page");
        }
        let size = Size {
            width: 400.0,
            height: 400.0,
        };
        let mut host = EngineHost::new(Browser::new(resources), size);
        host.watch_logins();
        host.navigate("https://app.ceri.invalid/").expect("page");
        host.render().expect("frame");
        host
    }

    fn press(host: &mut EngineHost, y: f32) {
        let (x, button) = (10.0, PointerButton::Primary);
        for event in [
            InputEvent::PointerMove { x, y },
            InputEvent::PointerDown { x, y, button },
            InputEvent::PointerUp { x, y, button },
            InputEvent::Click { x, y },
        ] {
            host.input(event).expect("input");
        }
    }

    fn write(host: &mut EngineHost, text: &str) {
        let text = text.to_string();
        host.input(InputEvent::TextInput { text }).expect("text");
    }

    fn sent(name: &str, password: &str) -> LoginEvent {
        LoginEvent::Form(LoginSent::Sent {
            name: name.to_string(),
            password: password.to_string(),
        })
    }

    fn fill(on_sight: bool) -> LoginFill {
        LoginFill {
            origin: "https://app.ceri.invalid".to_string(),
            name: "ann".to_string(),
            password: "secret".to_string(),
            new: false,
            on_sight,
        }
    }

    // the fields are as wide as the page
    fn told(host: &mut EngineHost) -> Vec<LoginEvent> {
        let mut events = host.take_login_events();
        for event in &mut events {
            if let LoginEvent::Field(Some(field)) = event {
                field.area[0] = field.area[0].round();
                field.area[2] = 400.0;
            }
        }
        events
    }

    // only what the forms had to say, without the fields that came and went
    fn forms(host: &mut EngineHost) -> Vec<LoginEvent> {
        let mut events = host.take_login_events();
        events.retain(|event| matches!(event, LoginEvent::Form(_)));
        events
    }

    #[test]
    fn a_login_is_told_of_as_it_is_sent_and_again_once_it_was_right() {
        let mut host = host(FORM);
        assert_eq!(host.take_login_events(), []);
        press(&mut host, 20.0);
        let field = |kind, top, typed: &str| {
            LoginEvent::Field(Some(LoginField {
                kind,
                area: [0.0, top, 400.0, 40.0],
                typed: typed.to_string(),
            }))
        };
        let name = |typed| field(LoginFieldKind::Name, 0.0, typed);
        assert_eq!(told(&mut host), [name("")]);
        write(&mut host, "ann");
        assert_eq!(told(&mut host), [name("ann")]);
        press(&mut host, 20.0);
        assert_eq!(told(&mut host), [name("ann")]);
        press(&mut host, 60.0);
        let password = |typed| field(LoginFieldKind::Password, 40.0, typed);
        assert_eq!(told(&mut host), [LoginEvent::Field(None), password("")]);
        write(&mut host, "secret");
        assert_eq!(told(&mut host), [password("******")]);
        press(&mut host, 100.0);
        assert!(
            host.take_login_events()
                .starts_with(&[sent("ann", "secret")])
        );
        // the page after it asks for no password
        host.tick(20).expect("tick");
        let mut later = forms(&mut host);
        later.dedup();
        assert!(later.is_empty() || later == [LoginEvent::Form(LoginSent::Left)]);
        assert_eq!(host.browser.current_url().unwrap().path(), "/in");
    }

    #[test]
    fn a_form_that_stays_and_a_link_away_from_it_settle_nothing() {
        let mut host = host(&format!(
            "{FORM}<script>document.forms[0].onsubmit = (e) => {{ e.preventDefault(); more.textContent = 'Wrong password' }}</script>"
        ));
        press(&mut host, 60.0);
        host.take_login_events();
        write(&mut host, "typo");
        host.input(InputEvent::KeyDown {
            key: "Enter".to_string(),
        })
        .expect("key");
        assert_eq!(forms(&mut host), [sent("", "typo")]);
        host.tick(20).expect("tick");
        assert_eq!(forms(&mut host), []);
        // the page shows that the next try was right without loading another one
        host.evaluate("p.value = 'right'; document.forms[0].onsubmit = (e) => { e.preventDefault(); e.target.remove() }")
            .expect("script");
        press(&mut host, 100.0);
        assert_eq!(
            forms(&mut host),
            [sent("", "right"), LoginEvent::Form(LoginSent::Left)]
        );

        // pressing the fields sends nothing, and neither does going elsewhere
        for shown in ["", "e.preventDefault()"] {
            let mut host = self::host(&format!(
                "{FORM}<script>document.forms[0].onsubmit = (e) => {{ {shown} }}</script>"
            ));
            press(&mut host, 60.0);
            host.take_login_events();
            write(&mut host, "typo");
            press(&mut host, 60.0);
            press(&mut host, 20.0);
            press(&mut host, 300.0);
            assert_eq!(forms(&mut host), []);
            if shown.is_empty() {
                press(&mut host, 140.0);
                host.tick(20).expect("tick");
                assert_eq!(host.browser.current_url().unwrap().path(), "/lost");
            } else {
                press(&mut host, 100.0);
                assert_eq!(forms(&mut host), [sent("", "typo")]);
                host.navigate("https://app.ceri.invalid/lost")
                    .expect("page");
            }
            host.render().expect("frame");
            host.logins.as_mut().unwrap().looked_at = None;
            assert_eq!(forms(&mut host), []);
        }
    }

    #[test]
    fn a_login_on_hand_waits_for_an_empty_form_of_its_own_site() {
        let mut host = host("<p id=more></p>");
        let read = "document.querySelector('#p') ? n.value + ':' + p.value : 'none'";
        host.fill_login(fill(true)).expect("fill");
        host.take_login_events();
        assert_eq!(host.evaluate(read).as_deref(), Ok("none"));
        host.evaluate("more.innerHTML = '<input id=n><input id=p type=password>'")
            .expect("script");
        host.logins.as_mut().unwrap().looked_at = None;
        host.take_login_events();
        assert_eq!(host.evaluate(read).as_deref(), Ok("ann:secret"));

        // what the user typed stays, unless they pick the login
        for typed in ["n.value = 'bob'; p.value = ''", "p.value = 'typed'"] {
            host.evaluate(typed).expect("script");
            let before = host.evaluate(read);
            host.fill_login(fill(true)).expect("fill");
            host.take_login_events();
            assert_eq!(host.evaluate(read), before);
        }
        host.fill_login(fill(false)).expect("fill");
        assert_eq!(host.evaluate(read).as_deref(), Ok("ann:secret"));

        let elsewhere = LoginFill {
            origin: "https://other.example".to_string(),
            password: "not for here".to_string(),
            ..fill(false)
        };
        host.fill_login(elsewhere).expect("fill");
        assert_eq!(host.evaluate(read).as_deref(), Ok("ann:secret"));
    }

    // the login may be gone by the time the site shows its form again
    #[test]
    fn a_login_that_waits_for_a_form_is_not_for_the_next_page() {
        let mut host = host(FORM);
        host.navigate("https://app.ceri.invalid/in").expect("page");
        host.fill_login(fill(true)).expect("fill");
        host.take_login_events();
        host.navigate("https://app.ceri.invalid/").expect("page");
        host.render().expect("frame");
        host.logins.as_mut().unwrap().looked_at = None;
        host.take_login_events();
        assert_eq!(host.evaluate("n.value + ':' + p.value").as_deref(), Ok(":"));

        host.fill_login(fill(true)).expect("fill");
        host.take_login_events();
        assert_eq!(
            host.evaluate("n.value + ':' + p.value").as_deref(),
            Ok("ann:secret")
        );
    }

    #[test]
    fn only_a_form_that_the_user_sees_is_filled_in_by_itself() {
        for hidden in [
            "opacity: 0",
            "position: absolute; left: -900px",
            "height: 0; overflow: hidden",
            "clip-path: inset(50%)",
            "position: relative; z-index: -1",
            "visibility: hidden",
        ] {
            let mut host = host(&format!(
                "<style>body {{ background: #fff }} #over {{ position: absolute; inset: 0; background: #fff }}</style>
                <div style='{hidden}'>{FORM}</div><div id=over style='z-index: -1'></div>"
            ));
            if hidden.contains("z-index") {
                host.evaluate("over.style.zIndex = 0").expect("script");
            }
            host.fill_login(fill(true)).expect("fill");
            host.take_login_events();
            assert_eq!(
                host.evaluate("n.value + p.value").as_deref(),
                Ok(""),
                "{hidden}"
            );
        }
        // the name of an earlier step is not for the page to be told again
        let mut host =
            host(&FORM.replace("id=n style='", "id=n style='position:absolute;left:-900px;"));
        host.fill_login(fill(true)).expect("fill");
        host.take_login_events();
        assert_eq!(
            host.evaluate("n.value + ':' + p.value").as_deref(),
            Ok(":secret")
        );
        // a sign-up is not the place for a password in use
        let mut host =
            self::host(&FORM.replace("type=password", "type=password autocomplete=new-password"));
        host.fill_login(fill(true)).expect("fill");
        host.take_login_events();
        assert_eq!(host.evaluate("n.value + ':' + p.value").as_deref(), Ok(":"));
    }
}
