use super::object::ObjectHandle;
use super::operations::is_primitive;
use super::*;

const COOKIES_FILE_NAME: &str = "cookies.bin";
const COOKIES_MAGIC: &[u8] = b"CERI-COOKIES\0";
const COOKIES_FORMAT_VERSION: u32 = 1;
// what one site may keep, as in browsers
const MAX_COOKIES: usize = 180;
const MAX_PAIR_BYTES: usize = 4096;
const MAX_ATTRIBUTE_BYTES: usize = 1024;
const MAX_LIFETIME_MS: f64 = 400.0 * 86_400_000.0;
const SAME_SITE: [&str; 3] = ["strict", "lax", "none"];
const PREFIXES: [&str; 4] = ["__host-", "__secure-", "__http-", "__hosthttp-"];
const MALFORMED: &str =
    "Cookie was malformed and could not be stored, due to problem(s) while parsing.";

#[derive(Clone, Copy)]
pub(super) enum CookieMember {
    Get,
    GetAll,
    Set,
    Delete,
    // tells the page of the oldest change it has not heard of
    Announce,
}

// a cookie as script sets and reads it; none of these are HttpOnly
#[derive(Clone, Debug, PartialEq)]
pub struct PageCookie {
    pub name: String,
    pub value: String,
    // only for a cookie that names its domain
    pub domain: Option<String>,
    pub path: String,
    // in milliseconds since 1970
    pub expires: Option<f64>,
    // strict, lax or none
    pub same_site: Option<&'static str>,
    pub secure: bool,
    pub partitioned: bool,
}

// what a page last read from the browser's jar, by its address. it holds until the script that
// read it is done or a request has been answered
pub(super) type ReadCookies = Rc<RefCell<Option<(String, Vec<PageCookie>)>>>;

impl PageCookie {
    fn replaces(&self, other: &Self) -> bool {
        self.name == other.name
            && self.domain == other.domain
            && self.path == other.path
            && self.partitioned == other.partitioned
    }

    fn is_visible_at(&self, path: &str) -> bool {
        path.strip_prefix(self.path.as_str()).is_some_and(|rest| {
            rest.is_empty() || self.path.ends_with('/') || rest.starts_with('/')
        })
    }

    // what is asked of every cookie, whichever way the page sets it
    fn is_acceptable(&self, page: &CookiePage) -> bool {
        let name = self.name.to_ascii_lowercase();
        let value = self.value.to_ascii_lowercase();
        let prefix_kept = match PREFIXES.iter().find(|prefix| name.starts_with(**prefix)) {
            Some(&"__host-") => self.secure && self.domain.is_none() && self.path == "/",
            Some(&"__secure-") => self.secure,
            // these two are for a server's HttpOnly cookies
            Some(_) => false,
            None => !(name.is_empty() && PREFIXES.iter().any(|prefix| value.starts_with(prefix))),
        };
        prefix_kept
            && self.name.len() + self.value.len() <= MAX_PAIR_BYTES
            && !(name.is_empty() && value.is_empty())
            && (page.secure || !self.secure)
            && (self.secure || !(self.partitioned || self.same_site == Some("none")))
    }
}

pub(super) struct CookieChange {
    cookie: PageCookie,
    deleted: bool,
}

// the address of the page a cookie is set or read on
struct CookiePage {
    host: String,
    path: String,
    secure: bool,
}

impl CookiePage {
    fn default_path(&self) -> &str {
        match self.path.rfind('/') {
            Some(end) if end > 0 => &self.path[..end],
            _ => "/",
        }
    }

    // the domain a cookie is kept under when it names this one, or None if the page may not
    fn domain(&self, named: &str) -> Option<Option<String>> {
        let named = named.to_ascii_lowercase();
        let single = !named.contains('.')
            || self.host.starts_with('[')
            || self.host.parse::<std::net::Ipv4Addr>().is_ok();
        if named == self.host {
            return Some((!single).then_some(named));
        }
        let parent = self
            .host
            .strip_suffix(named.as_str())
            .is_some_and(|rest| rest.ends_with('.'));
        (parent && !single).then_some(Some(named))
    }
}

#[derive(Default)]
pub(super) struct CookieJar {
    // in the order they were first set
    cookies: Vec<PageCookie>,
    file: Option<PathBuf>,
    stored: Vec<u8>,
}

impl CookieJar {
    // an unreadable file counts as cleared cookies
    pub(super) fn under(directory: &Path) -> Self {
        let file = directory.join(COOKIES_FILE_NAME);
        let stored = disk::read(&file).unwrap_or_default();
        Self {
            cookies: decode(&stored).unwrap_or_default(),
            file: Some(file),
            stored,
        }
    }

    // cookies without an expiry time end with the program
    pub(super) fn persist(&mut self) -> io::Result<()> {
        let Some(file) = &self.file else {
            return Ok(());
        };
        let kept: Vec<_> = self
            .cookies
            .iter()
            .filter_map(|cookie| Some((cookie, cookie.expires?)))
            .collect();
        if kept.is_empty() && self.stored.is_empty() {
            return Ok(());
        }
        let bytes = encode(&kept)?;
        if bytes != self.stored {
            atomic_write(file, &bytes)?;
            self.stored = bytes;
        }
        Ok(())
    }

    fn put(&mut self, cookie: PageCookie, now: f64) -> Option<CookieChange> {
        self.drop_expired(now);
        let existing = self.cookies.iter().position(|old| cookie.replaces(old));
        if cookie.expires.is_some_and(|expires| expires <= now) {
            let cookie = self.cookies.remove(existing?);
            return Some(CookieChange {
                cookie,
                deleted: true,
            });
        }
        match existing {
            Some(index) if self.cookies[index] == cookie => return None,
            Some(index) => self.cookies[index] = cookie.clone(),
            None => {
                if self.cookies.len() == MAX_COOKIES {
                    self.cookies.remove(0);
                }
                self.cookies.push(cookie.clone());
            }
        }
        Some(CookieChange {
            cookie,
            deleted: false,
        })
    }

    fn drop_expired(&mut self, now: f64) {
        self.cookies
            .retain(|cookie| cookie.expires.is_none_or(|expires| expires > now));
    }

    // the cookies a page sees, those of the longest path first
    fn visible(&mut self, path: &str, now: f64) -> Vec<PageCookie> {
        self.drop_expired(now);
        let mut cookies: Vec<_> = self
            .cookies
            .iter()
            .filter(|cookie| cookie.is_visible_at(path))
            .cloned()
            .collect();
        cookies.sort_by_key(|cookie| std::cmp::Reverse(cookie.path.len()));
        cookies
    }
}

fn encode(cookies: &[(&PageCookie, f64)]) -> io::Result<Vec<u8>> {
    let mut writer = StorageWriter::new();
    writer.bytes.extend_from_slice(COOKIES_MAGIC);
    writer.write_u32(COOKIES_FORMAT_VERSION);
    writer.write_count(cookies.len(), MAX_COOKIES, "cookies")?;
    for (cookie, expires) in cookies {
        writer.write_string(&cookie.name, MAX_PAIR_BYTES, "cookie name")?;
        writer.write_string(&cookie.value, MAX_PAIR_BYTES, "cookie value")?;
        writer.write_optional_string(
            cookie.domain.as_deref(),
            MAX_ATTRIBUTE_BYTES,
            "cookie domain",
        )?;
        writer.write_string(&cookie.path, MAX_STORAGE_TEXT_BYTES, "cookie path")?;
        writer.write_u64(expires.to_bits());
        writer.write_optional_string(cookie.same_site, MAX_ATTRIBUTE_BYTES, "cookie site")?;
        writer.write_bool(cookie.secure);
        writer.write_bool(cookie.partitioned);
    }
    Ok(writer.bytes)
}

fn decode(bytes: &[u8]) -> io::Result<Vec<PageCookie>> {
    let mut reader = StorageReader::new(bytes);
    if reader.take(COOKIES_MAGIC.len())? != COOKIES_MAGIC
        || reader.read_u32()? != COOKIES_FORMAT_VERSION
    {
        return Err(storage_invalid("cookie file is not one of ceri's"));
    }
    (0..reader.read_count(MAX_COOKIES, "cookies")?)
        .map(|_| {
            Ok(PageCookie {
                name: reader.read_string(MAX_PAIR_BYTES, "cookie name")?,
                value: reader.read_string(MAX_PAIR_BYTES, "cookie value")?,
                domain: reader.read_optional_string(MAX_ATTRIBUTE_BYTES, "cookie domain")?,
                path: reader.read_string(MAX_STORAGE_TEXT_BYTES, "cookie path")?,
                expires: Some(f64::from_bits(reader.read_u64()?)),
                same_site: reader
                    .read_optional_string(MAX_ATTRIBUTE_BYTES, "cookie site")?
                    .and_then(|site| same_site(&site)),
                secure: reader.read_bool()?,
                partitioned: reader.read_bool()?,
            })
        })
        .collect()
}

fn same_site(name: &str) -> Option<&'static str> {
    SAME_SITE
        .into_iter()
        .find(|site| site.eq_ignore_ascii_case(name))
}

fn trimmed(text: &str) -> &str {
    text.trim_matches([' ', '\t'])
}

fn capped(expires: f64, now: f64) -> f64 {
    expires.min(now + MAX_LIFETIME_MS)
}

impl ScriptRuntime {
    fn cookie_page(&self) -> CookiePage {
        let url = crate::weburl::Url::parse(&self.location.borrow().to_string(), None);
        let host = url.as_ref().map_or("", |url| url.hostname()).to_string();
        CookiePage {
            secure: self.location.borrow().potentially_trustworthy(),
            path: url
                .map(|url| url.pathname())
                .filter(|path| path.starts_with('/'))
                .unwrap_or_else(|| "/".to_string()),
            host,
        }
    }

    // the browser's jar holds the cookies of a page on the web, along with what servers set
    fn cookies_in_reach(&self) -> Vec<PageCookie> {
        if let Some(provider) = &self.resource_provider {
            let page = ResourceRequest::get(self.location.borrow().clone());
            if let Some(cookies) = provider.page_cookies(&page) {
                return cookies;
            }
        }
        let (path, now) = (self.cookie_page().path, self.now_milliseconds());
        self.cookies.borrow_mut().visible(&path, now)
    }

    pub(super) fn document_cookie(&self) -> String {
        self.cookies_in_reach()
            .into_iter()
            .map(|cookie| match cookie.name.as_str() {
                "" => cookie.value,
                name => format!("{name}={}", cookie.value),
            })
            .collect::<Vec<_>>()
            .join("; ")
    }

    // one document.cookie assignment: a name=value pair and its attributes
    pub(super) fn set_document_cookie(&mut self, text: &str) {
        if text.chars().any(|c| c.is_ascii_control() && c != '\t') {
            return;
        }
        let page = self.cookie_page();
        let now = self.now_milliseconds();
        let mut parts = text.split(';');
        let pair = parts.next().unwrap_or_default();
        let (name, value) = pair.split_once('=').unwrap_or(("", pair));
        let mut cookie = PageCookie {
            name: trimmed(name).to_string(),
            value: trimmed(value).to_string(),
            domain: None,
            path: page.default_path().to_string(),
            expires: None,
            same_site: None,
            secure: false,
            partitioned: false,
        };
        let mut max_age = None;
        for attribute in parts {
            let (key, argument) = attribute.split_once('=').unwrap_or((attribute, ""));
            let argument = trimmed(argument);
            if argument.len() > MAX_ATTRIBUTE_BYTES {
                continue;
            }
            match trimmed(key).to_ascii_lowercase().as_str() {
                "max-age" => {
                    let digits = argument.strip_prefix('-').unwrap_or(argument);
                    if !digits.is_empty()
                        && digits.bytes().all(|byte| byte.is_ascii_digit())
                        && let Ok(seconds) = argument.parse::<f64>()
                    {
                        max_age = Some(now + seconds * 1000.0);
                    }
                }
                "expires" => {
                    let time = self.parse_date(argument);
                    if time.is_finite() {
                        cookie.expires = Some(time);
                    }
                }
                "path" => {
                    cookie.path = match argument.starts_with('/') {
                        true => argument.to_string(),
                        false => page.default_path().to_string(),
                    };
                }
                "domain" => {
                    let named = argument.strip_prefix('.').unwrap_or(argument);
                    if named.is_empty() {
                        cookie.domain = None;
                    } else if let Some(domain) = page.domain(named) {
                        cookie.domain = domain;
                    } else {
                        return;
                    }
                }
                "samesite" => cookie.same_site = same_site(argument),
                "secure" => cookie.secure = true,
                "partitioned" => cookie.partitioned = true,
                "httponly" => return,
                _ => {}
            }
        }
        // max-age wins over expires wherever each one comes
        cookie.expires = max_age.or(cookie.expires).map(|time| capped(time, now));
        if cookie.is_acceptable(&page) {
            self.put_cookie(cookie, &page, now);
        }
    }

    fn put_cookie(&mut self, cookie: PageCookie, page: &CookiePage, now: f64) {
        let change = match self.keep_in_browser(&cookie) {
            Some(change) => change,
            None => self.cookies.borrow_mut().put(cookie, now),
        };
        if let Some(change) = change.filter(|change| change.cookie.is_visible_at(&page.path)) {
            self.cookie_changes.push_back(change);
            self.schedule_native_task(
                navigator_apis::NavFunction::Cookies(CookieMember::Announce).into(),
            );
        }
    }

    // none where the browser keeps no cookies for the page, else what changed for a cookieStore
    fn keep_in_browser(&self, cookie: &PageCookie) -> Option<Option<CookieChange>> {
        let provider = self.resource_provider.as_ref()?;
        let request = ResourceRequest::get(self.location.borrow().clone());
        let held = |cookies: Vec<PageCookie>| cookies.into_iter().find(|old| cookie.replaces(old));
        let store = self.cookie_store.clone().map(Value::Object);
        let heard = store
            .and_then(|store| self.listener_target(&store))
            .and_then(|target| self.event_listeners.get(&target))
            .is_some_and(|listeners| !listeners.is_empty());
        if !heard {
            return provider.set_page_cookie(&request, cookie).then_some(None);
        }
        let before = held(provider.page_cookies(&request)?);
        provider.set_page_cookie(&request, cookie);
        let after = held(provider.page_cookies(&request)?);
        Some(match (before, after) {
            (before, Some(cookie)) if before.as_ref() != Some(&cookie) => Some(CookieChange {
                cookie,
                deleted: false,
            }),
            (Some(cookie), None) => Some(CookieChange {
                cookie,
                deleted: true,
            }),
            _ => None,
        })
    }

    pub(super) fn call_cookie_store(
        &mut self,
        member: CookieMember,
        this: &Value,
        arguments: &[Value],
    ) -> Result<Value, ScriptError> {
        let method = match member {
            CookieMember::Get => "get",
            CookieMember::GetAll => "getAll",
            CookieMember::Set => "set",
            CookieMember::Delete => "delete",
            CookieMember::Announce => {
                self.announce_cookie_change()?;
                return Ok(Value::Undefined);
            }
        };
        let failed = format!("Failed to execute '{method}' on 'CookieStore': ");
        let genuine = matches!((this.resolve(), &self.cookie_store), (Value::Object(object), Some(store))
            if ObjectHandle::ptr_eq(&object, store));
        let answer = if !genuine {
            Err(self.type_error(format!("{failed}Illegal invocation")))
        } else {
            match member {
                CookieMember::Get => self.read_cookies(&failed, arguments, true).map(|found| {
                    found
                        .first()
                        .map_or(Value::Null, |cookie| self.cookie_item(cookie, false))
                }),
                CookieMember::GetAll => self.read_cookies(&failed, arguments, false).map(|found| {
                    let items = found.iter().map(|cookie| self.cookie_item(cookie, false));
                    Self::new_array(items.collect())
                }),
                CookieMember::Set => self.store_cookie(&failed, arguments),
                CookieMember::Delete | CookieMember::Announce => {
                    self.delete_cookie(&failed, arguments)
                }
            }
        };
        let promise = match answer {
            Ok(value) => self.fulfilled_promise(value),
            Err(error) => {
                let reason = self.take_thrown(error);
                self.rejected_promise_value(reason)
            }
        };
        Ok(Value::Promise(promise))
    }

    fn cookie_item(&self, cookie: &PageCookie, deleted: bool) -> Value {
        let text = |text: &str| Value::String(text.into());
        let mut entries = vec![("domain", cookie.domain.as_deref().map_or(Value::Null, text))];
        if !deleted {
            let expires = cookie.expires.map_or(Value::Null, Value::Number);
            entries.push(("expires", expires));
        }
        entries.push(("name", text(&cookie.name)));
        entries.push(("partitioned", Value::Bool(cookie.partitioned)));
        entries.push(("path", text(&cookie.path)));
        if cookie.same_site.is_some() || !deleted {
            entries.push(("sameSite", text(cookie.same_site.unwrap_or("lax"))));
        }
        entries.push(("secure", Value::Bool(cookie.secure)));
        if !deleted {
            entries.push(("value", text(&cookie.value)));
        }
        let entries = entries.into_iter();
        self.object_from_entries(
            entries
                .map(|(key, value)| (key.to_string(), value))
                .collect(),
        )
    }

    // a string member of a cookie dictionary, None when it is not given
    fn cookie_text(&mut self, options: &Value, key: &str) -> Result<Option<String>, ScriptError> {
        match self.get_property(options, key)? {
            Value::Undefined => Ok(None),
            value => Ok(Some(self.coerce_string(value)?.to_string())),
        }
    }

    fn read_cookies(
        &mut self,
        failed: &str,
        arguments: &[Value],
        one: bool,
    ) -> Result<Vec<PageCookie>, ScriptError> {
        let (name, url) = match arguments.first() {
            None | Some(Value::Undefined | Value::Null) => (None, None),
            Some(name) if is_primitive(name) => {
                (Some(self.coerce_string(name.clone())?.to_string()), None)
            }
            Some(options) => (
                self.cookie_text(options, "name")?,
                self.cookie_text(options, "url")?,
            ),
        };
        if one && name.is_none() && url.is_none() {
            return Err(self.type_error(format!("{failed}CookieStoreGetOptions must not be empty")));
        }
        if let Some(url) = url {
            let here = self.location.borrow().to_string();
            let asked = self.resolve_document_url(&url).map(|url| url.to_string());
            let bare = |url: &str| url.split('#').next().unwrap_or_default().to_string();
            if asked.is_none_or(|asked| bare(&asked) != bare(&here)) {
                return Err(self.type_error(format!("{failed}URL must match the document URL")));
            }
        }
        let mut cookies = self.cookies_in_reach();
        if let Some(name) = name {
            cookies.retain(|cookie| cookie.name == trimmed(&name));
        }
        Ok(cookies)
    }

    fn store_cookie(&mut self, failed: &str, arguments: &[Value]) -> Result<Value, ScriptError> {
        let now = self.now_milliseconds();
        let page = self.cookie_page();
        let mut domain = None;
        let mut path = None;
        let mut expires = None;
        let mut max_age = None;
        let mut site = SAME_SITE[0];
        let mut partitioned = false;
        let (name, value) = match arguments {
            [] => {
                return Err(
                    self.type_error(format!("{failed}1 argument required, but only 0 present."))
                );
            }
            [name, value, ..] => (
                self.coerce_string(name.clone())?.to_string(),
                self.coerce_string(value.clone())?.to_string(),
            ),
            [init] if is_primitive(init) && !matches!(init, Value::Undefined | Value::Null) => {
                return Err(self.type_error(format!(
                    "{failed}The provided value is not of type 'CookieInit'."
                )));
            }
            [init] => {
                let init = match init {
                    Value::Undefined | Value::Null => &self.object_from_entries(Vec::new()),
                    init => init,
                };
                let unread = |key: &str, why: &str| {
                    format!("{failed}Failed to read the '{key}' property from 'CookieInit': {why}")
                };
                domain = match self.get_property(init, "domain")? {
                    Value::Undefined | Value::Null => None,
                    value => Some(self.coerce_string(value)?.to_string()),
                };
                for (key, time) in [("expires", &mut expires), ("maxAge", &mut max_age)] {
                    *time = match self.get_property(init, key)? {
                        Value::Undefined | Value::Null => None,
                        value => Some(self.coerce_number(value)?),
                    };
                    if time.is_some_and(|time| !time.is_finite()) {
                        let why = "The provided double value is non-finite.";
                        return Err(self.type_error(unread(key, why)));
                    }
                }
                let missing = "Required member is undefined.";
                let Some(name) = self.cookie_text(init, "name")? else {
                    return Err(self.type_error(unread("name", missing)));
                };
                partitioned = self.get_property(init, "partitioned")?.truthy();
                path = self.cookie_text(init, "path")?;
                if let Some(given) = self.cookie_text(init, "sameSite")? {
                    let Some(known) = SAME_SITE.into_iter().find(|site| *site == given) else {
                        let why = format!(
                            "The provided value '{given}' is not a valid enum value of type CookieSameSite."
                        );
                        return Err(self.type_error(unread("sameSite", &why)));
                    };
                    site = known;
                }
                let Some(value) = self.cookie_text(init, "value")? else {
                    return Err(self.type_error(unread("value", missing)));
                };
                (name, value)
            }
        };
        let cookie = new_cookie(&name, &value, domain.as_deref(), path, &page).and_then(|cookie| {
            if expires.is_some() && max_age.is_some() {
                return Err("Cookie expires and maxAge cannot both be specified");
            }
            let cookie = PageCookie {
                expires: max_age
                    .map(|seconds| now + seconds * 1000.0)
                    .or(expires)
                    .map(|time| capped(time, now)),
                same_site: Some(site),
                partitioned,
                ..cookie
            };
            match cookie.is_acceptable(&page) {
                true => Ok(cookie),
                false => Err(MALFORMED),
            }
        });
        match cookie {
            Ok(cookie) => self.put_cookie(cookie, &page, now),
            Err(why) => return Err(self.type_error(format!("{failed}{why}"))),
        }
        Ok(Value::Undefined)
    }

    fn delete_cookie(&mut self, failed: &str, arguments: &[Value]) -> Result<Value, ScriptError> {
        let page = self.cookie_page();
        let mut cookie = PageCookie {
            name: String::new(),
            value: String::new(),
            domain: None,
            path: "/".to_string(),
            expires: Some(f64::NEG_INFINITY),
            same_site: None,
            secure: true,
            partitioned: false,
        };
        let name = match arguments.first() {
            None => {
                return Err(
                    self.type_error(format!("{failed}1 argument required, but only 0 present."))
                );
            }
            Some(name) if is_primitive(name) && !matches!(name, Value::Undefined | Value::Null) => {
                self.coerce_string(name.clone())?.to_string()
            }
            Some(options) => {
                let options = match options {
                    Value::Undefined | Value::Null => &self.object_from_entries(Vec::new()),
                    options => options,
                };
                let domain = match self.get_property(options, "domain")? {
                    Value::Undefined | Value::Null => None,
                    value => Some(self.coerce_string(value)?.to_string()),
                };
                let Some(name) = self.cookie_text(options, "name")? else {
                    return Err(self.type_error(format!(
                        "{failed}Failed to read the 'name' property from 'CookieStoreDeleteOptions': Required member is undefined."
                    )));
                };
                cookie.partitioned = self.get_property(options, "partitioned")?.truthy();
                if let Some(path) = self.cookie_text(options, "path")? {
                    cookie.path = path;
                }
                cookie.domain = match named_domain(domain.as_deref(), &page) {
                    Ok(domain) => domain,
                    Err(why) => return Err(self.type_error(format!("{failed}{why}"))),
                };
                name
            }
        };
        cookie.name = trimmed(&name).to_string();
        let now = self.now_milliseconds();
        self.put_cookie(cookie, &page, now);
        Ok(Value::Undefined)
    }

    fn announce_cookie_change(&mut self) -> Result<(), ScriptError> {
        let target = self
            .cookie_store
            .as_ref()
            .and_then(|store| self.listener_target(&Value::Object(store.clone())));
        let (Some(change), Some(target)) = (self.cookie_changes.pop_front(), target) else {
            return Ok(());
        };
        let item = vec![self.cookie_item(&change.cookie, change.deleted)];
        let (changed, deleted) = match change.deleted {
            true => (Vec::new(), item),
            false => (item, Vec::new()),
        };
        let kind = "change".to_string();
        let event = self.new_event("CookieChangeEvent", kind, false, false, false, true);
        event.set_field("changed", Self::frozen_array(changed));
        event.set_field("deleted", Self::frozen_array(deleted));
        self.dispatch(&event, target)?;
        Ok(())
    }
}

fn named_domain(domain: Option<&str>, page: &CookiePage) -> Result<Option<String>, &'static str> {
    match domain {
        None => Ok(None),
        Some(domain) if domain.starts_with('.') => Err("Cookie domain cannot start with \".\""),
        Some(domain) => page
            .domain(domain)
            .ok_or("Cookie domain must domain-match current host"),
    }
}

// what CookieStore's set asks of a cookie before the checks any cookie gets
fn new_cookie(
    name: &str,
    value: &str,
    domain: Option<&str>,
    path: Option<String>,
    page: &CookiePage,
) -> Result<PageCookie, &'static str> {
    let (name, value) = (trimmed(name), trimmed(value));
    if name.contains('=') {
        return Err("Cookie name cannot contain '='");
    }
    if name.is_empty() && value.is_empty() {
        return Err("Cookie name and value both cannot be empty");
    }
    if name.is_empty() && value.contains('=') {
        return Err("Cookie value cannot contain '=' if the name is empty");
    }
    let prefix = name.to_ascii_lowercase();
    let host_only = prefix.starts_with("__host-");
    if prefix.starts_with("__http-") {
        return Err("Cookies with \"__Http-\" prefix cannot be set using the CookieStore API.");
    }
    if host_only && domain.is_some() {
        return Err("Cookies with \"__Host-\" prefix cannot have a domain");
    }
    let domain = named_domain(domain, page)?;
    let path = path.unwrap_or_else(|| "/".to_string());
    if !path.starts_with('/') {
        return Err("Cookie path must start with \"/\"");
    }
    if host_only && path != "/" {
        return Err("Cookies with \"__Host-\" prefix cannot have a non-\"/\" path");
    }
    let broken = |text: &str| text.contains(|c: char| c == ';' || c.is_ascii_control());
    if [name, value, &path].into_iter().any(broken) || path.len() > MAX_ATTRIBUTE_BYTES {
        return Err(MALFORMED);
    }
    Ok(PageCookie {
        name: name.to_string(),
        value: value.to_string(),
        domain,
        path,
        expires: None,
        same_site: None,
        secure: true,
        partitioned: false,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    struct Folder(PathBuf);

    impl Folder {
        fn new(name: &str) -> Self {
            let path =
                std::env::temp_dir().join(format!("ceri-cookies-{name}-{}", std::process::id()));
            let _ = fs::remove_dir_all(&path);
            Self(path)
        }
    }

    impl Drop for Folder {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    fn page(storage: &StorageHandle, url: &str) -> ScriptRuntime {
        let document = crate::dom::Document::parse("<p>").expect("the page parses");
        let mut runtime = ScriptRuntime::new(Rc::new(RefCell::new(document)));
        runtime.cookies = storage.borrow().cookies.clone();
        let url = AppUrl::parse_web(url).expect("the address parses");
        *runtime.location.borrow_mut() = url;
        runtime
    }

    fn ran(runtime: &mut ScriptRuntime, source: &str) -> Vec<String> {
        runtime.execute(source).expect("the script runs");
        runtime.advance_time(1).expect("the tasks run");
        runtime.logs().to_vec()
    }

    #[test]
    fn cookies_with_an_expiry_time_outlast_the_program_and_all_outlast_the_page() {
        let folder = Folder::new("kept");
        let open = || {
            let data = StorageData::load_from_directory(&folder.0).expect("the storage loads");
            Rc::new(RefCell::new(data))
        };
        let storage = open();
        let address = "https://app.test/";
        ran(
            &mut page(&storage, address),
            "document.cookie = 'short=1'; document.cookie = 'long=2; max-age=1000; samesite=strict';",
        );
        let read = "console.log(document.cookie)";
        assert_eq!(ran(&mut page(&storage, address), read), ["short=1; long=2"]);
        storage.borrow().persist().expect("the storage is written");
        let storage = open();
        assert_eq!(ran(&mut page(&storage, address), read), ["long=2"]);
        ran(
            &mut page(&storage, address),
            "document.cookie = 'long=; max-age=0'",
        );
        storage.borrow().persist().expect("the storage is written");
        assert_eq!(ran(&mut page(&open(), address), read), [""]);
        fs::write(folder.0.join(COOKIES_FILE_NAME), b"damaged").expect("the file is written");
        assert_eq!(ran(&mut page(&open(), address), read), [""]);
    }

    #[test]
    fn document_cookie_keeps_paths_domains_and_prefixes_apart() {
        let storage: StorageHandle = Rc::new(RefCell::new(StorageData::new()));
        ran(
            &mut page(&storage, "http://www.app.test/shop/cart"),
            "for (const text of [
                'root=1; path=/', 'here=2', 'cart=3; path=/shop/cart', 'other=4; path=/sho',
                'up=5; domain=.app.test; path=/', 'far=6; domain=else.test', 'tld=7; domain=test',
                'safe=8; secure', '__Host-a=9; path=/', '__Secure-b=1', 'none=1; samesite=none',
                'http=1; httponly', 'bad=1\\n', '', '=', 'age=1; max-age=1e9; path=/',
                'gone=1; max-age=-1',
            ]) document.cookie = text;",
        );
        let read = "console.log(document.cookie)";
        for (path, seen) in [
            ("shop/cart", "cart=3; here=2; root=1; up=5; age=1"),
            ("shop", "here=2; root=1; up=5; age=1"),
            ("shopping", "root=1; up=5; age=1"),
        ] {
            let address = format!("http://www.app.test/{path}");
            assert_eq!(ran(&mut page(&storage, &address), read), [seen], "{path}");
        }
    }

    // a browser that keeps the cookies of its pages itself, one server's among them
    #[derive(Default)]
    struct Kept(RefCell<Vec<PageCookie>>, Cell<usize>);

    impl ResourceProvider for Kept {
        fn provide(&self, _: &AppUrl) -> Result<Option<Resource>, NavigationError> {
            self.0.borrow_mut()[0].value.push('+');
            Ok(None)
        }

        fn page_cookies(&self, page: &ResourceRequest) -> Option<Vec<PageCookie>> {
            assert_eq!(page.url().to_string(), "https://app.test/");
            self.1.set(self.1.get() + 1);
            Some(self.0.borrow().clone())
        }

        fn set_page_cookie(&self, _: &ResourceRequest, cookie: &PageCookie) -> bool {
            let mut kept = self.0.borrow_mut();
            kept.retain(|old| !cookie.replaces(old));
            if !cookie.value.is_empty() {
                kept.push(cookie.clone());
            }
            true
        }
    }

    #[test]
    fn a_page_shares_its_cookies_with_the_browser() {
        let kept = Rc::new(Kept::default());
        kept.0.borrow_mut().push(PageCookie {
            name: "server".to_string(),
            value: "1".to_string(),
            domain: None,
            path: "/".to_string(),
            expires: None,
            same_site: None,
            secure: false,
            partitioned: false,
        });
        let storage: StorageHandle = Rc::new(RefCell::new(StorageData::new()));
        let mut page = page(&storage, "https://app.test/");
        page.resource_provider = Some(kept.clone());
        page.base_url = Some(AppUrl::parse_web("https://app.test/").unwrap());
        page.web_mode = true;
        page.name_referrers();
        ran(
            &mut page,
            "document.cookie = 'token=a:b=; path=/; secure'; for (let i = 0; i < 9; i++) document.cookie;",
        );
        assert_eq!(kept.1.get(), 1);
        assert_eq!(kept.0.borrow()[1].value, "a:b=");
        assert!(storage.borrow().cookies.borrow().cookies.is_empty());
        let seen = ran(
            &mut page,
            "console.log(document.cookie);
            const x = new XMLHttpRequest(); x.open('GET', '/more', false); try { x.send(); } catch {}
            console.log(document.cookie);
            cookieStore.onchange = e => console.log(JSON.stringify([...e.changed, ...e.deleted].map(c => c.name)), e.deleted.length);
            document.cookie = 'token=2; path=/'; document.cookie = 'token=2; path=/'; document.cookie = 'token=; path=/; max-age=0';",
        );
        assert_eq!(
            seen,
            [
                "server=1; token=a:b=",
                "server=1+; token=a:b=",
                r#"["token"] 0"#,
                r#"["token"] 1"#,
            ]
        );
    }

    // the wording and the events are Edge's
    #[test]
    fn cookie_store_reads_sets_deletes_and_tells_of_changes() {
        let storage: StorageHandle = Rc::new(RefCell::new(StorageData::new()));
        let seen = ran(
            &mut page(&storage, "https://app.test/a"),
            "cookieStore.onchange = e => console.log('changed', JSON.stringify([e.changed, e.deleted]), e.isTrusted, e.bubbles);
            (async () => {
                const no = async (...run) => { for (const f of run) await f().catch(e => console.log(e.message)); };
                await cookieStore.set(' a ', '1');
                await cookieStore.set({name: 'b', value: '2', path: '/other'});
                console.log(JSON.stringify(await cookieStore.get('a')), await cookieStore.get('b'), (await cookieStore.getAll()).length);
                await no(
                    () => cookieStore.get(), () => cookieStore.get({url: '/b'}), () => cookieStore.set('a'),
                    () => cookieStore.set({name: 'a'}), () => cookieStore.set('a=b', ''), () => cookieStore.set('a', 'b;c'),
                    () => cookieStore.set({name: 'a', value: '', domain: 'b.test'}), () => cookieStore.delete({}),
                    () => CookieStore.prototype.set.call({}, 'a', 'b'));
                await cookieStore.set('a', '1');
                document.cookie = 'a=3; path=/';
                await cookieStore.delete('a');
                await cookieStore.delete('a');
            })();",
        );
        let item = r#"{"domain":null,"expires":null,"name":"a","partitioned":false,"path":"/","sameSite":"strict","secure":true,"value":"1"}"#;
        assert_eq!(
            seen,
            [
                format!("{item} null 1").as_str(),
                "Failed to execute 'get' on 'CookieStore': CookieStoreGetOptions must not be empty",
                "Failed to execute 'get' on 'CookieStore': URL must match the document URL",
                "Failed to execute 'set' on 'CookieStore': The provided value is not of type 'CookieInit'.",
                "Failed to execute 'set' on 'CookieStore': Failed to read the 'value' property from 'CookieInit': Required member is undefined.",
                "Failed to execute 'set' on 'CookieStore': Cookie name cannot contain '='",
                &format!("Failed to execute 'set' on 'CookieStore': {MALFORMED}"),
                "Failed to execute 'set' on 'CookieStore': Cookie domain must domain-match current host",
                "Failed to execute 'delete' on 'CookieStore': Failed to read the 'name' property from 'CookieStoreDeleteOptions': Required member is undefined.",
                "Failed to execute 'set' on 'CookieStore': Illegal invocation",
                &format!("changed [[{item}],[]] true false"),
                r#"changed [[{"domain":null,"expires":null,"name":"a","partitioned":false,"path":"/","sameSite":"lax","secure":false,"value":"3"}],[]] true false"#,
                r#"changed [[],[{"domain":null,"name":"a","partitioned":false,"path":"/","secure":false}]] true false"#,
            ]
        );
    }
}
