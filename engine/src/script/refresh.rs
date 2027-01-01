// a page that sends its visitor on after a while, with a refresh header or a meta element that
// stands in for one

use super::*;

impl ScriptRuntime {
    pub(crate) fn set_refresh_header(&mut self, value: Option<String>) {
        self.refresh_header = value;
    }

    // the wait starts once the page has loaded
    pub(super) fn schedule_refresh(&mut self) {
        let of_header = self.refresh_header.take();
        let found = of_header.as_deref().and_then(parse_refresh).or_else(|| {
            let document = self.document.borrow();
            document
                .descendants(document.root())
                .filter_map(|node| document.element(node))
                .filter(|element| element.name == "meta")
                .filter(|element| {
                    element
                        .attr("http-equiv")
                        .is_some_and(|name| name.trim().eq_ignore_ascii_case("refresh"))
                })
                .find_map(|element| parse_refresh(element.attr("content")?))
        });
        let Some((seconds, reference)) = found else {
            return;
        };
        let reference = match reference.is_empty() {
            true => self.location.borrow().without_fragment().to_string(),
            false => {
                // what a base element changes
                let node = self.document_node();
                let Some(url) = self.resolve_node_url(node, &reference) else {
                    return;
                };
                url.to_string()
            }
        };
        self.tasks.push(ScheduledTask {
            id: 0,
            asked: 0,
            chain: 0,
            due: self.clock.saturating_add(seconds.saturating_mul(1000)),
            callback: Value::Undefined,
            arguments: Vec::new(),
            kind: TaskKind::Refresh(reference),
            handle: None,
        });
    }
}

// the seconds to wait and the address, which is empty for the page itself
fn parse_refresh(value: &str) -> Option<(u64, String)> {
    let value = value.trim_start_matches(|letter: char| letter.is_ascii_whitespace());
    let digits = value.len() - value.trim_start_matches(|c: char| c.is_ascii_digit()).len();
    let seconds = match &value[..digits] {
        "" if !value.starts_with('.') => return None,
        "" => 0,
        digits => digits.parse().unwrap_or(u64::MAX),
    };
    let rest = value[digits..].trim_start_matches(|c: char| c.is_ascii_digit() || c == '.');
    if !rest.starts_with(|c: char| c.is_ascii_whitespace() || c == ';' || c == ',')
        && !rest.is_empty()
    {
        return None;
    }
    let rest = rest.trim_ascii_start();
    let rest = rest
        .strip_prefix([';', ','])
        .unwrap_or(rest)
        .trim_ascii_start();
    let named = rest
        .get(..3)
        .filter(|name| name.eq_ignore_ascii_case("url"))
        .and_then(|_| rest[3..].trim_ascii_start().strip_prefix('='))
        .map_or(rest, str::trim_ascii_start);
    let address = match named.chars().next().filter(|quote| "'\"".contains(*quote)) {
        Some(quote) => named[1..].split(quote).next().unwrap_or_default(),
        None => named,
    };
    Some((seconds, address.trim_ascii_end().to_string()))
}

#[cfg(test)]
mod tests {
    use super::parse_refresh;
    use crate::{Browser, ResourceBundle};

    #[test]
    fn a_refresh_is_a_time_and_maybe_an_address() {
        for (value, expected) in [
            ("5", Some((5, ""))),
            (" 0; url=/next", Some((0, "/next"))),
            ("3;URL='/a b'x", Some((3, "/a b"))),
            ("1.5, url = \"/q\"", Some((1, "/q"))),
            ("2 /plain", Some((2, "/plain"))),
            ("2; /plain ", Some((2, "/plain"))),
            (".5;url=/half", Some((0, "/half"))),
            ("7;url", Some((7, "url"))),
            ("0;url=", Some((0, ""))),
            ("soon", None),
            ("5x; url=/next", None),
            ("", None),
        ] {
            let expected = expected.map(|(seconds, address)| (seconds, address.to_string()));
            assert_eq!(parse_refresh(value), expected, "{value:?}");
        }
    }

    #[test]
    fn a_page_goes_on_once_its_time_is_up_and_leaves_no_entry() {
        let mut resources = ResourceBundle::default();
        for (path, html) in [
            ("/index.html", "<p>first"),
            (
                "/wait",
                "<base href=/deep/><meta http-equiv=Refresh content='2; url=next?a#b'><script>window.x = 1</script>",
            ),
            ("/deep/next", "<p>there"),
            (
                "/plain",
                "<noscript><meta http-equiv=refresh content='0;url=/deep/next'></noscript><meta http-equiv=refresh content='0;url=javascript:x()'>",
            ),
        ] {
            resources
                .insert(path, "text/html", html.as_bytes().to_vec())
                .expect("page");
        }
        let mut browser = Browser::new(resources);
        browser.navigate("https://app.ceri.invalid/").expect("page");
        browser
            .navigate("https://app.ceri.invalid/wait")
            .expect("page");
        let at = |browser: &Browser| browser.current_url().expect("url").path().to_string();
        browser.advance_time(1500).expect("time");
        assert_eq!(at(&browser), "/wait");
        browser.advance_time(1000).expect("time");
        assert_eq!(at(&browser), "/deep/next");
        let url = browser.evaluate_script("location.href");
        assert_eq!(url.as_deref(), Ok("https://app.ceri.invalid/deep/next?a#b"));
        assert!(browser.go(-1).expect("back"));
        assert_eq!(at(&browser), "/");

        browser
            .navigate("https://app.ceri.invalid/plain")
            .expect("page");
        browser.advance_time(1000).expect("time");
        assert_eq!(at(&browser), "/plain");
    }
}
