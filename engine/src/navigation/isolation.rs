use super::{AppUrl, NavigationError, ResourceRequest, ResourceResponse};
use std::collections::BTreeMap;
use std::sync::Arc;

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(crate) enum Embedder {
    #[default]
    None,
    RequireCorp,
    Credentialless,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(crate) enum RequestMode {
    #[default]
    NoCors,
    Cors,
    SameOrigin,
    Frame,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
enum ResourcePolicy {
    #[default]
    Unspecified,
    SameOrigin,
    SameSite,
    CrossOrigin,
}

// the features the engine holds a page to, each with the origins its Permissions-Policy names
type Permissions = Arc<[(&'static str, Vec<String>)]>;

const HELD_TO: [&str; 4] = [
    "camera",
    "cross-origin-isolated",
    "geolocation",
    "microphone",
];

#[derive(Clone, Debug, Default)]
pub(crate) struct ResponsePolicy {
    pub(crate) embedder: Embedder,
    resource: ResourcePolicy,
    permissions: Permissions,
}

#[derive(Clone, Debug)]
pub(crate) struct PagePolicy {
    pub(crate) embedder: Embedder,
    pub(crate) isolated: bool,
    pub(crate) cluster: Arc<()>,
    permissions: Permissions,
    pub(crate) site: fn(&str) -> &str,
}

impl Default for PagePolicy {
    fn default() -> Self {
        Self {
            embedder: Embedder::None,
            isolated: false,
            cluster: Arc::new(()),
            permissions: Permissions::default(),
            site: |host| host,
        }
    }
}

fn key(field: &str) -> Option<(&str, &str)> {
    let first = *field.as_bytes().first()?;
    if !first.is_ascii_lowercase() && first != b'*' {
        return None;
    }
    let end = field
        .bytes()
        .take_while(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || b"_-.*".contains(c))
        .count();
    Some(field.split_at(end))
}

fn bare_item(field: &str) -> Option<(&str, &str)> {
    let end = match *field.as_bytes().first()? {
        b'"' => {
            let mut chars = field.bytes().enumerate().skip(1);
            loop {
                match chars.next()? {
                    (i, b'"') => break i + 1,
                    (_, b'\\') => {
                        if !matches!(chars.next()?.1, b'\\' | b'"') {
                            return None;
                        }
                    }
                    (_, 0x20..=0x7e) => {}
                    _ => return None,
                }
            }
        }
        b'?' if matches!(field.as_bytes().get(1), Some(b'0' | b'1')) => 2,
        b':' => {
            let (encoded, _) = field[1..].split_once(':')?;
            let payload = encoded.trim_end_matches('=');
            if !payload
                .bytes()
                .all(|c| c.is_ascii_alphanumeric() || matches!(c, b'+' | b'/'))
                || payload.len() % 4 == 1
                || encoded.len() - payload.len() > 2
                || (encoded != payload && !encoded.len().is_multiple_of(4))
            {
                return None;
            }
            encoded.len() + 2
        }
        b'0'..=b'9' | b'-' => {
            let digits = field.strip_prefix('-').unwrap_or(field);
            let whole = digits.bytes().take_while(u8::is_ascii_digit).count();
            if !(1..=15).contains(&whole) {
                return None;
            }
            let mut n = field.len() - digits.len() + whole;
            if let Some(decimal) = digits[whole..].strip_prefix('.') {
                let fraction = decimal.bytes().take_while(u8::is_ascii_digit).count();
                if whole > 12 || !(1..=3).contains(&fraction) {
                    return None;
                }
                n += fraction + 1;
            }
            n
        }
        b'a'..=b'z' | b'A'..=b'Z' | b'*' => field
            .bytes()
            .take_while(|&c| super::is_http_token_byte(c) || matches!(c, b':' | b'/'))
            .count(),
        _ => return None,
    };
    Some(field.split_at(end))
}

fn parameters(mut field: &str) -> Option<&str> {
    while let Some(next) = field.strip_prefix(';') {
        field = key(next.trim_start_matches(' '))?.1;
        if let Some(value) = field.strip_prefix('=') {
            field = bare_item(value)?.1;
        }
    }
    Some(field)
}

pub(crate) fn policy_token(header: &str) -> Option<&str> {
    let (token, tail) = bare_item(header.trim_matches([' ', '\t']))?;
    parameters(tail)?.is_empty().then_some(token)
}

// a comma inside a string belongs to the item, never to the next directive
fn read_permissions(mut field: &str) -> Option<Permissions> {
    let mut permissions: Vec<(&'static str, Vec<String>)> = Vec::new();
    loop {
        let (name, rest) = key(field.trim_start_matches([' ', '\t']))?;
        let held_to = HELD_TO.into_iter().find(|feature| *feature == name);
        let mut origins = Vec::new();
        if let Some(value) = rest.strip_prefix('=') {
            let list = value.starts_with('(');
            field = value.strip_prefix('(').unwrap_or(value);
            loop {
                if list {
                    field = field.trim_start_matches(' ');
                    if let Some(end) = field.strip_prefix(')') {
                        field = end;
                        break;
                    }
                }
                let (item, tail) = bare_item(field)?;
                if held_to.is_some() {
                    match item {
                        "*" | "self" => origins.push(item.to_owned()),
                        r#""*""# => origins.push("*".to_string()),
                        _ if item.starts_with('"') => {
                            let address = &item[1..item.len() - 1];
                            if !address.contains(['\\', '@'])
                                && let Ok(url) = AppUrl::parse_web(address)
                            {
                                origins.push(url.origin().to_owned());
                            }
                        }
                        _ => {}
                    }
                }
                field = parameters(tail)?;
                if !list {
                    break;
                }
                if !field.starts_with([' ', ')']) {
                    return None;
                }
            }
        } else {
            field = rest;
        }
        // the last of a name counts, as in any structured header
        if let Some(feature) = held_to {
            permissions.retain(|(earlier, _)| *earlier != feature);
            permissions.push((feature, origins));
        }
        field = parameters(field)?.trim_start_matches([' ', '\t']);
        if field.is_empty() {
            return Some(permissions.into());
        }
        field = field.strip_prefix(',')?;
    }
}

fn permits(permissions: &Permissions, feature: &str, own: &str, target: &str) -> bool {
    let list = permissions.iter().find(|(name, _)| *name == feature);
    list.is_none_or(|(_, origins)| {
        origins.iter().any(|entry| {
            if entry == "*" || entry == target || (entry == "self" && target == own) {
                return true;
            }
            let Some((scheme, suffix)) = entry.split_once("://*.") else {
                return false;
            };
            target.split_once("://").is_some_and(|(protocol, host)| {
                scheme == protocol
                    && host
                        .strip_suffix(suffix)
                        .is_some_and(|prefix| prefix.len() > 1 && prefix.ends_with('.'))
            })
        })
    })
}

impl Embedder {
    pub(crate) fn from_headers(headers: &BTreeMap<String, String>) -> Self {
        match headers
            .get("cross-origin-embedder-policy")
            .and_then(|s| policy_token(s))
        {
            Some("require-corp") => Self::RequireCorp,
            Some("credentialless") => Self::Credentialless,
            _ => Self::None,
        }
    }
}

impl ResourcePolicy {
    fn from_headers(headers: &BTreeMap<String, String>) -> Self {
        match headers
            .get("cross-origin-resource-policy")
            .map(|v| v.trim())
        {
            Some("same-origin") => Self::SameOrigin,
            Some("same-site") => Self::SameSite,
            Some("cross-origin") => Self::CrossOrigin,
            _ => Self::Unspecified,
        }
    }

    fn allows(self, client: &PagePolicy, from: &AppUrl, to: &AppUrl, require: bool) -> bool {
        if from.origin() == to.origin() {
            return true;
        }
        match self {
            Self::Unspecified => !require,
            Self::SameOrigin => false,
            Self::SameSite => {
                (from.scheme() == "https" || to.scheme() != "https")
                    && (client.site)(from.hostname()) == (client.site)(to.hostname())
            }
            Self::CrossOrigin => true,
        }
    }
}

impl ResponsePolicy {
    pub(crate) fn from_headers(headers: &BTreeMap<String, String>) -> Self {
        let permissions = headers
            .get("permissions-policy")
            .and_then(|value| read_permissions(value))
            .unwrap_or_default();
        Self {
            embedder: Embedder::from_headers(headers),
            resource: ResourcePolicy::from_headers(headers),
            permissions,
        }
    }

    pub(crate) fn page(&self, url: &AppUrl, isolated: bool, site: fn(&str) -> &str) -> PagePolicy {
        let secure = url.potentially_trustworthy();
        PagePolicy {
            cluster: Arc::new(()),
            isolated: isolated
                && secure
                && self.embedder != Embedder::None
                && permits(
                    &self.permissions,
                    "cross-origin-isolated",
                    url.origin(),
                    url.origin(),
                ),
            embedder: if secure {
                self.embedder
            } else {
                Embedder::None
            },
            permissions: self.permissions.clone(),
            site,
        }
    }
}

impl PagePolicy {
    pub(crate) fn packaged() -> Self {
        Self {
            isolated: true,
            ..Self::default()
        }
    }

    pub(crate) fn child(
        &self,
        parent: &str,
        page: Option<&super::FramePage>,
        allowed: bool,
    ) -> Self {
        let mut policy = self.clone();
        let target = page.map_or(parent, |p| p.url.origin());
        policy.isolated = allowed && self.delegates_to(parent, target);
        if let Some(page) = page {
            let child = page
                .origin_policy
                .page(&page.url, policy.isolated, self.site);
            policy = Self {
                cluster: self.cluster.clone(),
                ..child
            };
        }
        policy
    }

    pub(crate) fn allows_child(&self, from: &AppUrl, to: &AppUrl, policy: &ResponsePolicy) -> bool {
        self.embedder == Embedder::None
            || (policy.embedder != Embedder::None && policy.resource.allows(self, from, to, true))
    }

    pub(crate) fn delegates_to(&self, own: &str, target: &str) -> bool {
        self.isolated && self.permits("cross-origin-isolated", own, target)
    }

    // whether the page's own policy leaves a feature to pages of the target origin
    pub(crate) fn permits(&self, feature: &str, own: &str, target: &str) -> bool {
        permits(&self.permissions, feature, own, target)
    }

    pub(crate) fn omit_credentials(&self, page: &AppUrl, request: &ResourceRequest) -> bool {
        self.embedder == Embedder::Credentialless
            && request.mode == RequestMode::NoCors
            && (request.tainted || page.origin() != request.url().origin())
    }

    pub(crate) fn check(
        &self,
        page: &AppUrl,
        request: &ResourceRequest,
        response: Option<ResourceResponse>,
    ) -> Result<Option<ResourceResponse>, NavigationError> {
        let Some(reply) = response else {
            return Ok(None);
        };
        let url = request.url();
        let allowed = match request.mode {
            RequestMode::NoCors if url.is_web() && page.origin() != url.origin() => {
                let require = self.embedder == Embedder::RequireCorp
                    || self.embedder == Embedder::Credentialless && request.sends_credentials();
                ResourcePolicy::from_headers(reply.headers()).allows(self, page, url, require)
            }
            _ => true,
        };
        if !allowed {
            return Err(NavigationError::ResourceProvider(format!(
                "Cross-origin policy refused {url}"
            )));
        }
        Ok(Some(reply))
    }
}
