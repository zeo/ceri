// the login forms of a page: which fields take a name and a password, what the user typed in
// them, and filling them in as an edit of the user's. the host keeps the logins

use super::*;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum LoginFieldKind {
    Name,
    Password,
    // one that a password is made up for, as on a page to sign up or to change it
    NewPassword,
}

const SMALLEST_IN_SIGHT: f32 = 8.0;

#[derive(Clone, Copy, PartialEq, Eq)]
enum Role {
    Text { named: bool },
    Password { new: bool, current: bool },
    // a name kept from an earlier step, which is never shown
    Hidden,
}

struct Input {
    node: NodeId,
    // the form it is sent with, none for the ones that a page's script reads by itself
    form: Option<NodeId>,
    role: Role,
}

impl Input {
    fn is_password(&self) -> bool {
        matches!(self.role, Role::Password { .. })
    }
}

struct LoginForm {
    name: Option<NodeId>,
    // each with whether it takes a new one
    passwords: Vec<(NodeId, bool)>,
    new: bool,
}

impl ScriptRuntime {
    fn login_role(&self, node: NodeId, element: &Element) -> Option<Role> {
        if element.name != "input" {
            return None;
        }
        let hints = element
            .attr("autocomplete")
            .unwrap_or_default()
            .to_ascii_lowercase();
        let hinted = |hint: &str| hints.split_ascii_whitespace().any(|name| name == hint);
        if hinted("one-time-code") || hints.contains("cc-") {
            return None;
        }
        let password = Role::Password {
            new: hinted("new-password"),
            current: hinted("current-password"),
        };
        // a page shows a password by turning its field into one for text
        if self.password_fields.contains(&node) {
            return Some(password);
        }
        let kind = element
            .attr("type")
            .unwrap_or_default()
            .to_ascii_lowercase();
        match kind.as_str() {
            "password" => Some(password),
            "hidden" => {
                let name = element
                    .attr("name")
                    .unwrap_or_default()
                    .to_ascii_lowercase();
                let known = ["username", "user", "userid", "email", "login"];
                (hinted("username") || known.contains(&name.as_str())).then_some(Role::Hidden)
            }
            "button" | "checkbox" | "color" | "date" | "datetime-local" | "file" | "image"
            | "month" | "number" | "radio" | "range" | "reset" | "search" | "submit" | "time"
            | "week" => None,
            _ => Some(Role::Text {
                named: hinted("username"),
            }),
        }
    }

    // in the order the page shows them, those inside of components included
    fn login_inputs(&self) -> Vec<Input> {
        let document = self.document.borrow();
        let form_of = |mut node: NodeId| loop {
            let form = document
                .form_owner(node)
                .or_else(|| document.form_ancestor(node));
            if form.is_some() {
                return form;
            }
            (node, _) = document.shadow_host(document.tree_root(node))?;
        };
        let mut found = Vec::new();
        let mut waiting = vec![document.root()];
        while let Some(node) = waiting.pop() {
            if let Some(role) = document
                .element(node)
                .and_then(|element| self.login_role(node, element))
            {
                found.push(Input {
                    node,
                    form: form_of(node),
                    role,
                });
            }
            waiting.extend(document.children(node).iter().rev());
            waiting.extend(document.shadow_root(node));
        }
        found
    }

    // the form a field is part of, or the first that asks for a password
    fn login_form(&mut self, near: Option<NodeId>) -> Option<LoginForm> {
        let mut inputs = self.login_inputs();
        if near.is_none() && !inputs.iter().any(Input::is_password) {
            return None;
        }
        inputs.retain(|input| {
            input.role != Role::Hidden && !self.is_disabled(input.node) && self.is_shown(input.node)
        });
        let of = match near {
            Some(near) => inputs.iter().find(|input| input.node == near),
            None => inputs.iter().find(|input| input.is_password()),
        };
        let form = of?.form;
        inputs.retain(|input| input.form == form);
        let passwords: Vec<_> = inputs
            .iter()
            .filter_map(|input| match input.role {
                Role::Password { new, .. } => Some((input.node, new)),
                _ => None,
            })
            .collect();
        let first = inputs.iter().position(Input::is_password);
        let mut names = inputs[..first.unwrap_or(inputs.len())].iter().rev();
        let last = names.clone().next().filter(|_| first.is_some());
        let named = names.find(|input| input.role == Role::Text { named: true });
        let name = named.or(last).map(|input| input.node);
        if name.is_none() && passwords.is_empty() {
            return None;
        }
        let known = inputs
            .iter()
            .any(|input| matches!(input.role, Role::Password { current: true, .. }));
        let new = !known && (passwords.len() > 1 || passwords.iter().any(|(_, new)| *new));
        Some(LoginForm {
            name,
            passwords,
            new,
        })
    }

    // the field of a login that has the focus
    pub(crate) fn login_focus(&mut self) -> Option<LoginFieldKind> {
        let _heap = heap::enter(self.heap_id);
        let node = self
            .focused_element
            .filter(|&node| self.is_text_control(node) && !self.is_readonly(node))?;
        let form = self.login_form(Some(node))?;
        if let Some(&(_, new)) = form.passwords.iter().find(|(field, _)| *field == node) {
            if !self.password_fields.contains(&node) {
                self.password_fields.push(node);
            }
            return Some(match new || form.new {
                true => LoginFieldKind::NewPassword,
                false => LoginFieldKind::Password,
            });
        }
        (form.name == Some(node)).then_some(LoginFieldKind::Name)
    }

    // whether a press there is about the fields of a form, or nothing, and does not send it
    pub(crate) fn is_beside_buttons(&self, node: NodeId) -> bool {
        let document = self.document.borrow();
        let bare = |element: &Element| matches!(element.name.as_str(), "html" | "body" | "form");
        document.element(node).is_none_or(bare)
            || std::iter::once(node)
                .chain(document.ancestors(node))
                .filter_map(|node| document.element(node))
                .any(|element| match element.name.as_str() {
                    "label" | "select" | "textarea" => true,
                    "input" => !element.attr("type").is_some_and(|kind| {
                        ["submit", "image", "button"]
                            .iter()
                            .any(|button| kind.eq_ignore_ascii_case(button))
                    }),
                    _ => false,
                })
    }

    pub(crate) fn typed_in_focus(&self) -> String {
        self.focused_element
            .and_then(|field| self.control_value(field))
            .unwrap_or_default()
    }

    pub(crate) fn asks_for_password(&mut self) -> bool {
        let _heap = heap::enter(self.heap_id);
        self.login_form(None).is_some()
    }

    // the name and the password that sending the form in use would give away
    pub(crate) fn typed_login(&self) -> Option<(String, String)> {
        let inputs = self.login_inputs();
        let value = |input: &Input| self.control_value(input.node).unwrap_or_default();
        let filled = |input: &&Input| input.is_password() && !value(input).is_empty();
        let focused = inputs
            .iter()
            .find(|input| Some(input.node) == self.focused_element)
            .filter(|near| {
                inputs
                    .iter()
                    .any(|input| input.form == near.form && filled(&input))
            });
        let form = focused.or_else(|| inputs.iter().find(filled))?.form;
        let ours = || inputs.iter().filter(|input| input.form == form);
        let passwords: Vec<_> = ours().filter(filled).map(&value).collect();
        // the old one comes first where one is changed, and the new one is asked for twice
        let password = match passwords.as_slice() {
            [first, second] if first == second => first,
            [_, new, ..] => new,
            [only] => only,
            [] => return None,
        };
        let before: Vec<_> = ours().take_while(|input| !input.is_password()).collect();
        let text = |input: &&&Input| matches!(input.role, Role::Text { .. });
        let named = |input: &&Input| {
            matches!(input.role, Role::Text { named: true } | Role::Hidden)
                && !value(input).is_empty()
        };
        let name = before
            .iter()
            .rev()
            .filter(text)
            .find(|input| input.role == Role::Text { named: true } && !value(input).is_empty())
            .or_else(|| {
                before
                    .iter()
                    .rev()
                    .filter(text)
                    .find(|input| !value(input).is_empty())
            })
            .copied()
            .or_else(|| ours().find(named))
            .or_else(|| inputs.iter().find(named));
        Some((name.map(value).unwrap_or_default(), password.clone()))
    }

    // whether there was a form to fill in; a new password goes to every field that asks for it
    pub(crate) fn fill_login(
        &mut self,
        name: &str,
        password: &str,
        new: bool,
    ) -> Result<bool, ScriptError> {
        let _heap = heap::enter(self.heap_id);
        let near = self.focused_element;
        let Some(form) = near
            .and_then(|near| self.login_form(Some(near)))
            .or_else(|| self.login_form(None))
        else {
            return Ok(false);
        };
        if let Some(field) = form.name.filter(|_| !name.is_empty()) {
            self.fill_field(field, name)?;
        }
        let marked = form.passwords.iter().any(|(_, new)| *new);
        let skipped = usize::from(new && !marked && form.passwords.len() > 2);
        let fields: Vec<_> = form
            .passwords
            .iter()
            .filter(|(_, takes_new)| !new || !marked || *takes_new)
            .skip(skipped)
            .take(if new { usize::MAX } else { 1 })
            .map(|(field, _)| *field)
            .collect();
        for field in fields {
            self.fill_field(field, password)?;
        }
        Ok(true)
    }

    // fills in the form that a page shows by itself, once there is one. false until then
    pub(crate) fn fill_login_on_sight(
        &mut self,
        name: &str,
        password: &str,
    ) -> Result<bool, ScriptError> {
        let _heap = heap::enter(self.heap_id);
        let Some(form) = self.login_form(None) else {
            return Ok(false);
        };
        let Some(&(field, _)) = form.passwords.first() else {
            return Ok(false);
        };
        if !self.is_in_sight(field) {
            return Ok(false);
        }
        let holds = |runtime: &Self, field| runtime.control_value(field).unwrap_or_default();
        let named = form.name.map(|field| holds(self, field));
        // a page that remembers someone else wants their password
        let other = named
            .as_deref()
            .is_some_and(|held| !held.is_empty() && held != name);
        if form.new || other || !holds(self, field).is_empty() {
            return Ok(true);
        }
        if named.is_some_and(|held| held.is_empty())
            && let Some(field) = form.name.filter(|&field| self.is_in_sight(field))
        {
            self.fill_field(field, name)?;
        }
        self.fill_field(field, password)?;
        Ok(true)
    }

    // a script that is after logins hides a form from the user for the browser to fill in
    fn is_in_sight(&mut self, field: NodeId) -> bool {
        self.bounding_box(field).is_some_and(|area| {
            let middle = |start: f32, size: f32| f64::from(start + size / 2.0);
            let (x, y) = (middle(area.x, area.width), middle(area.y, area.height));
            area.width.min(area.height) >= SMALLEST_IN_SIGHT
                && self.element_from_point(x, y) == Some(field)
        }) && self.renders(field, true, true)
    }
}

#[cfg(test)]
mod tests {
    use super::LoginFieldKind;
    use crate::{Browser, ResourceBundle, Size};

    const VIEWPORT: Size = Size {
        width: 600.0,
        height: 600.0,
    };

    fn page(html: &str) -> Browser {
        let mut resources = ResourceBundle::default();
        resources
            .insert("/index.html", "text/html", html.as_bytes().to_vec())
            .expect("page");
        let mut browser = Browser::new(resources);
        browser
            .navigate("https://app.ceri.invalid/")
            .expect("the page loads");
        browser.layout(VIEWPORT).expect("the page is laid out");
        browser
    }

    fn values(browser: &mut Browser) -> String {
        browser
            .evaluate_script("[...document.querySelectorAll('input')].map(i => i.value).join()")
            .expect("the values")
    }

    fn focus(browser: &mut Browser, field: &str) -> Option<LoginFieldKind> {
        browser
            .evaluate_script(&format!("document.querySelector('{field}').focus()"))
            .expect("focus");
        browser.login_focus()
    }

    #[test]
    fn a_login_goes_to_the_form_with_the_password() {
        let mut browser = page(
            r#"<form><input type=search value=q></form>
            <form id=f><input id=n type=email><input type=checkbox><input id=p type=password></form>
            <script>window.heard = []; for (const type of ["input", "change"])
                f.addEventListener(type, (e) => heard.push(type + " " + e.target.id + " " + e.isTrusted));</script>"#,
        );
        assert_eq!(browser.typed_login(), None);
        assert!(browser.fill_login("ann", "secret", false).unwrap());
        assert_eq!(values(&mut browser), "q,ann,on,secret");
        assert_eq!(
            browser.evaluate_script("heard.join()").as_deref(),
            Ok("input n true,change n true,input p true,change p true")
        );
        assert_eq!(
            browser.typed_login(),
            Some(("ann".to_string(), "secret".to_string()))
        );
        assert_eq!(focus(&mut browser, "#n"), Some(LoginFieldKind::Name));
        assert_eq!(focus(&mut browser, "#p"), Some(LoginFieldKind::Password));
        assert_eq!(focus(&mut browser, "[type=search]"), None);

        // a password that is shown is one still
        browser
            .evaluate_script("p.type = 'text'; p.value = 'other'")
            .unwrap();
        assert_eq!(
            browser.typed_login(),
            Some(("ann".to_string(), "other".to_string()))
        );
    }

    #[test]
    fn a_password_that_is_made_up_goes_to_each_field_that_asks_for_it() {
        let mut browser = page("<input id=n><input id=a type=password><input id=b type=password>");
        assert_eq!(focus(&mut browser, "#a"), Some(LoginFieldKind::NewPassword));
        assert!(browser.fill_login("", "made up", true).unwrap());
        assert_eq!(values(&mut browser), ",made up,made up");

        let mut browser = page(
            "<form><input id=o type=password value=old><input type=password><input type=password></form>",
        );
        assert!(browser.fill_login("", "new", true).unwrap());
        assert_eq!(values(&mut browser), "old,new,new");
        assert_eq!(
            browser.typed_login(),
            Some((String::new(), "new".to_string()))
        );

        let mut browser = page(
            "<input id=o type=password autocomplete=current-password><input type=password autocomplete=new-password>",
        );
        assert_eq!(focus(&mut browser, "#o"), Some(LoginFieldKind::Password));
        assert!(browser.fill_login("", "known", false).unwrap());
        assert_eq!(values(&mut browser), "known,");
        assert!(browser.fill_login("", "new", true).unwrap());
        assert_eq!(values(&mut browser), "known,new");
    }

    #[test]
    fn a_login_in_two_steps_keeps_its_name() {
        let mut browser = page(
            r#"<input id=n type=email autocomplete="username webauthn"><button>Next</button>"#,
        );
        assert_eq!(focus(&mut browser, "#n"), Some(LoginFieldKind::Name));
        assert!(browser.fill_login("ann", "secret", false).unwrap());
        assert_eq!(values(&mut browser), "ann");
        assert_eq!(browser.typed_login(), None);
        assert!(!browser.asks_for_password());

        // the second step has the name along without showing it
        let mut browser = page(
            r#"<input type=email autocomplete=username value=ann style="display:none"><input type=password value=secret>"#,
        );
        assert!(browser.asks_for_password());
        assert_eq!(
            browser.typed_login(),
            Some(("ann".to_string(), "secret".to_string()))
        );
        // any other field for an address is no login
        let mut browser = page("<form><input id=n type=email></form>");
        assert_eq!(focus(&mut browser, "#n"), None);
        assert!(!browser.fill_login("ann", "secret", false).unwrap());
    }

    #[test]
    fn fields_inside_of_components_are_found_and_hidden_ones_are_not() {
        let mut browser = page(
            r#"<form style="display:none"><input type=password></form><form><x-field kind=text></x-field><x-field kind=password></x-field></form>
            <script>customElements.define("x-field", class extends HTMLElement {
                connectedCallback() {
                    this.attachShadow({ mode: "open" }).innerHTML = `<label><input type=${this.getAttribute("kind")}></label>`;
                }
            });
            window.read = () => [...document.querySelectorAll("x-field")].map((field) => field.shadowRoot.querySelector("input").value).join();</script>"#,
        );
        assert!(browser.fill_login("ann", "secret", false).unwrap());
        assert_eq!(
            browser.evaluate_script("read()").as_deref(),
            Ok("ann,secret")
        );
        assert_eq!(values(&mut browser), "");
        // a field for the code of a second step, or of a card, takes no password
        let mut browser = page(
            "<input type=password autocomplete=one-time-code><input type=password autocomplete=cc-csc>",
        );
        assert!(!browser.asks_for_password());
    }
}
