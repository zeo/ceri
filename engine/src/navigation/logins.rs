// login forms, for a host that keeps logins: see script/logins.rs

use super::{Browser, NavigationError, script_error};
use crate::script::LoginFieldKind;

impl Browser {
    // the kind of the field that has the focus, where it takes part of a login
    pub fn login_focus(&mut self) -> Option<LoginFieldKind> {
        self.page.as_mut()?.runtime.login_focus()
    }

    pub(crate) fn typed_in_login_field(&self, kind: LoginFieldKind) -> String {
        let typed = self.page.as_ref().map(|page| page.runtime.typed_in_focus());
        let typed = typed.unwrap_or_default();
        match kind {
            LoginFieldKind::Name => typed,
            _ => "*".repeat(typed.chars().count()),
        }
    }

    // what a press where the pointer is does to a form
    pub(crate) fn press_on_form(&self) -> FormPress {
        let parts = self.page.as_ref().zip(self.hovered());
        let Some((page, over)) = parts else {
            return FormPress::Stays;
        };
        // a link that stays on the page is a button by another name
        let without_fragment = |url: &str| url.split('#').next().map(str::to_string);
        let here = self.current_url().map(|url| url.to_string());
        let elsewhere = self.hovered_link().is_some_and(|link| {
            link.starts_with("http")
                && without_fragment(&link) != here.as_deref().and_then(without_fragment)
        });
        match elsewhere {
            true => FormPress::Leaves,
            false if page.runtime.is_beside_buttons(over) => FormPress::Stays,
            false => FormPress::MaySend,
        }
    }

    // the name and the password as they are typed, for a host to keep once they turn out right
    pub fn typed_login(&self) -> Option<(String, String)> {
        self.page.as_ref()?.runtime.typed_login()
    }

    pub fn asks_for_password(&mut self) -> bool {
        self.page
            .as_mut()
            .is_some_and(|page| page.runtime.asks_for_password())
    }

    // fills in the form in use, or the first one that asks for a password; a new password goes to
    // every field that wants it. false without such a form
    pub fn fill_login(
        &mut self,
        name: &str,
        password: &str,
        new: bool,
    ) -> Result<bool, NavigationError> {
        let page = self.page.as_mut().ok_or(NavigationError::NoPage)?;
        let filled = page
            .runtime
            .fill_login(name, password, new)
            .map_err(script_error)?;
        self.process_pending_navigation()?;
        Ok(filled)
    }

    // fills in a form that nobody asked for yet, unless something is typed there. false while the
    // page shows none
    pub fn fill_login_on_sight(
        &mut self,
        name: &str,
        password: &str,
    ) -> Result<bool, NavigationError> {
        let page = self.page.as_mut().ok_or(NavigationError::NoPage)?;
        let done = page
            .runtime
            .fill_login_on_sight(name, password)
            .map_err(script_error)?;
        self.process_pending_navigation()?;
        Ok(done)
    }

    // whether the page is of the origin its address names, which a sandbox can take from it
    pub fn has_own_origin(&self) -> bool {
        (self.page.as_ref()).is_some_and(|page| page.runtime.window_link().sandbox().origin)
    }

    // changes whenever the fields of a page, or the one in use, may be others
    pub(crate) fn login_stamp(&self) -> Option<LoginStamp> {
        let page = self.page.as_ref()?;
        Some(LoginStamp {
            document: self.document_id()?,
            focused: page.runtime.focused_field(),
            structure: page.document.borrow().structural_stamp(),
        })
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) enum FormPress {
    MaySend,
    Stays,
    // the user gives up on the form, as with the link for a forgotten password
    Leaves,
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) struct LoginStamp {
    pub(crate) document: u64,
    pub(crate) focused: Option<crate::dom::NodeId>,
    pub(crate) structure: u64,
}
