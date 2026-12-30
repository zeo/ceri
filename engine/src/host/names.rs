// follows the classes and ids of a live page, for a host that hides parts of pages by them

use super::EngineHost;
use crate::navigation::KnownNames;
use std::time::{Duration, Instant};

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PageNames {
    // the first of a page, for which the ones before are gone
    pub fresh: bool,
    // each class with a dot in front and each id with a number sign
    pub names: Vec<String>,
}

#[derive(Default)]
pub(super) struct NameWatch {
    known: KnownNames,
    // going over a big page after every change would slow it down
    rests_until: Option<Instant>,
}

impl EngineHost {
    // starts over with the page on show when it is watched already
    pub(super) fn watch_names(&mut self) {
        self.names = Some(NameWatch::default());
    }

    // when a page that has changed can be gone over again
    pub(super) fn names_wait(&self) -> Option<Duration> {
        let watch = self.names.as_ref()?;
        let until = watch.rests_until?;
        self.browser
            .has_changed_names(&watch.known)
            .then(|| until.saturating_duration_since(Instant::now()))
    }

    pub(super) fn take_names(&mut self) -> Option<PageNames> {
        let watch = self.names.as_mut()?;
        if !self.browser.has_changed_names(&watch.known) {
            return None;
        }
        let fresh = watch.known.document() != self.browser.document_id();
        let started = Instant::now();
        if !fresh && watch.rests_until.is_some_and(|until| started < until) {
            return None;
        }
        let names = self.browser.new_names(&mut watch.known);
        let ended = Instant::now();
        let rest =
            ((ended - started) * 20).clamp(Duration::from_millis(50), Duration::from_secs(1));
        watch.rests_until = Some(ended + rest);
        (fresh || !names.is_empty()).then_some(PageNames { fresh, names })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{Browser, ResourceBundle, Size};

    #[test]
    fn names_are_told_of_once_and_from_the_start_on_another_page() {
        let mut resources = ResourceBundle::default();
        for (path, html) in [
            (
                "/index.html",
                "<body class='a b'><p id=x class='b c'></p><div id=host></div>",
            ),
            ("/next", "<p class=c></p>"),
        ] {
            resources
                .insert(path, "text/html", html.as_bytes().to_vec())
                .expect("page");
        }
        let size = Size {
            width: 200.0,
            height: 200.0,
        };
        let mut host = EngineHost::new(Browser::new(resources), size);
        host.navigate("https://app.ceri.invalid/").expect("page");
        assert_eq!(host.take_names(), None);
        host.watch_names();
        let told = |host: &mut EngineHost| {
            let told = host.take_names()?;
            Some((told.fresh, told.names.join(" ")))
        };
        let first = Some((true, ".a .b .c #x #host".to_string()));
        assert_eq!(told(&mut host), first);
        assert_eq!((told(&mut host), host.names_wait()), (None, None));
        host.watch_names();
        assert_eq!(told(&mut host), first);

        let long = "z".repeat(200);
        host.evaluate(&format!(
            "document.body.className = 'b late {long}';
             document.getElementById('host').attachShadow({{ mode: 'open' }}).innerHTML = '<i class=own></i>'"
        ))
        .expect("script");
        // not while it rests from the last time, which the worker waits for
        assert_eq!(told(&mut host), None);
        assert!(host.names_wait().is_some_and(|wait| !wait.is_zero()));
        host.names.as_mut().unwrap().rests_until = None;
        assert_eq!(told(&mut host), Some((false, ".late".to_string())));

        host.navigate("https://app.ceri.invalid/next")
            .expect("page");
        assert_eq!(told(&mut host), Some((true, ".c".to_string())));
    }
}
