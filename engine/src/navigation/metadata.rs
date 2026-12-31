// what a request tells the server about itself, as the fetch metadata specification has it: what
// it is for, how it is made, how far the page that asks is from the address, and whether the
// user brought it about

use super::{AppUrl, RequestMode, ResourceDestination, ResourceRequest};

// how far a page is from what it asks for, the furthest last
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub enum Distance {
    SameOrigin,
    SameSite,
    CrossSite,
}

impl Distance {
    /// from the address or the origin of a page to another one. `site` gives the part of a host
    /// that one owner holds
    pub fn between(page: &str, other: &str, site: fn(&str) -> &str) -> Self {
        let parsed = |address| AppUrl::parse_web(address).ok().filter(AppUrl::is_web);
        match (parsed(page), parsed(other)) {
            (Some(page), Some(other)) if page.origin() == other.origin() => Self::SameOrigin,
            (Some(page), Some(other))
                if page.scheme() == other.scheme()
                    && site(page.hostname()) == site(other.hostname()) =>
            {
                Self::SameSite
            }
            _ => Self::CrossSite,
        }
    }

    pub fn name(self) -> &'static str {
        match self {
            Self::SameOrigin => "same-origin",
            Self::SameSite => "same-site",
            Self::CrossSite => "cross-site",
        }
    }

    pub fn named(name: &str) -> Option<Self> {
        [Self::SameOrigin, Self::SameSite, Self::CrossSite]
            .into_iter()
            .find(|distance| distance.name() == name)
    }
}

// what a page leaves the server to choose from
fn accepted(destination: ResourceDestination) -> Option<&'static str> {
    match destination {
        ResourceDestination::Document | ResourceDestination::Frame => None,
        ResourceDestination::Style => Some("text/css,*/*;q=0.1"),
        ResourceDestination::Image => Some(crate::image::ACCEPTED),
        _ => Some("*/*"),
    }
}

impl ResourceRequest {
    // has the headers say all of it, for a request of the page of an origin or of the user
    pub(crate) fn described(self, page: Option<&str>, site: fn(&str) -> &str) -> Self {
        if !self.url().is_web() {
            return self;
        }
        let destination = self.destination();
        let navigates = matches!(
            destination,
            ResourceDestination::Document | ResourceDestination::Frame
        );
        let mut request = match accepted(destination) {
            Some(kinds) => self.accepting(kinds),
            None => self,
        };
        let mut told = Vec::new();
        if navigates {
            told.push(("upgrade-insecure-requests", "1"));
        }
        // others could read or change what an address in the clear is told
        if request.url().potentially_trustworthy() {
            let distance = page.map(|page| {
                (request.passed().iter().map(String::as_str))
                    .chain([request.url().origin()])
                    .map(|other| Distance::between(page, other, site))
                    .max()
                    .unwrap_or(Distance::CrossSite)
            });
            told.push(("sec-fetch-dest", request.purpose()));
            told.push((
                "sec-fetch-mode",
                match request.mode {
                    _ if navigates => "navigate",
                    RequestMode::Cors => "cors",
                    RequestMode::SameOrigin => "same-origin",
                    RequestMode::NoCors | RequestMode::Frame => "no-cors",
                },
            ));
            told.push(("sec-fetch-site", distance.map_or("none", Distance::name)));
            if navigates && request.is_by_user() {
                told.push(("sec-fetch-user", "?1"));
            }
        }
        for (name, value) in told {
            request.set_header(name, value);
        }
        request
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    // the last two labels, which is enough for these names
    fn owner(host: &str) -> &str {
        let mut dots = host.rmatch_indices('.');
        dots.nth(1).map_or(host, |(at, _)| &host[at + 1..])
    }

    fn told(request: ResourceRequest, page: Option<&str>) -> String {
        let request = request.described(page, owner);
        let told = ["dest", "mode", "site", "user"].map(|name| {
            let value = request.headers().get(&format!("sec-fetch-{name}"));
            value.map_or("-", String::as_str).to_string()
        });
        told.join(" ")
    }

    fn get(url: &str) -> ResourceRequest {
        ResourceRequest::get(AppUrl::parse_web(url).unwrap())
    }

    #[test]
    fn a_request_says_what_it_is_for_and_how_far_it_goes() {
        let page = Some("https://www.shop.test");
        for (url, site) in [
            ("https://www.shop.test/a", "same-origin"),
            ("https://img.shop.test/a", "same-site"),
            ("https://www.shop.test:8443/a", "same-site"),
            ("https://other.test/a", "cross-site"),
        ] {
            assert_eq!(told(get(url), page), format!("empty no-cors {site} -"));
        }
        let between = |page| Distance::between(page, "https://www.shop.test", owner);
        assert_eq!(
            between("https://www.shop.test/cart?a#b"),
            Distance::SameOrigin
        );
        assert_eq!(between("null"), Distance::CrossSite);
        // another scheme is another site, and an address in the clear is told nothing
        assert_eq!(told(get("http://www.shop.test/a"), page), "- - - -");
        assert_eq!(
            told(get("https://www.shop.test/a"), Some("http://www.shop.test")),
            "empty no-cors cross-site -"
        );
        let image = get("https://www.shop.test/a").with_destination(ResourceDestination::Image);
        assert_eq!(
            told(image.clone().for_mode(RequestMode::Cors, false), page),
            "image cors same-origin -"
        );
        // the furthest address on the way counts, also once it comes back
        let sent_on = image
            .redirected(AppUrl::parse_web("https://other.test/b").unwrap(), 302)
            .redirected(AppUrl::parse_web("https://www.shop.test/c").unwrap(), 302);
        assert_eq!(told(sent_on, page), "image no-cors cross-site -");
    }

    #[test]
    fn a_navigation_says_whether_the_user_or_a_page_brought_it_about() {
        let open = || get("https://www.shop.test/").with_top_level(true);
        assert_eq!(
            told(open().led(None, true), None),
            "document navigate none ?1"
        );
        let page = Some("https://news.test");
        assert_eq!(
            told(open().led(None, false), page),
            "document navigate cross-site -"
        );
        let request = open().described(None, owner);
        assert_eq!(request.headers()["upgrade-insecure-requests"], "1");
        assert!(!request.headers().contains_key("accept"));
        let style = get("http://www.shop.test/a.css").with_destination(ResourceDestination::Style);
        let style = style.described(page, owner);
        assert_eq!(style.headers()["accept"], "text/css,*/*;q=0.1");
        assert!(!style.headers().contains_key("upgrade-insecure-requests"));
    }
}
