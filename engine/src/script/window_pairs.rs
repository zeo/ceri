// windows that another browser runs: the ones a page opened, and the one that opened it. this
// side keeps a copy of the frames over there, and all it says to them goes out as bytes

use super::messaging::Message;
use super::remote::WindowLink;
use super::*;
use crate::layout::Size;
use crate::navigation::{OpenIn, WindowRequest};
use std::rc::Weak;

pub(super) const MAX_FRAMES: usize = 1024;
pub(super) const MAX_NESTING: usize = 32;

pub(super) const STATE: u8 = 0;
pub(super) const MESSAGE: u8 = 1;
pub(super) const NAVIGATE: u8 = 2;
const CLOSE: u8 = 3;

// what a page's cross-origin-opener-policy leaves of the windows it opened or was opened by
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(crate) enum OpenerPolicy {
    #[default]
    Open,
    AllowPopups,
    SameOrigin,
    Isolated,
}

impl OpenerPolicy {
    pub(crate) fn parse(header: Option<&str>, embedded: bool) -> Self {
        let value = header.and_then(crate::navigation::isolation::policy_token);
        match value.unwrap_or_default() {
            "same-origin" if embedded => Self::Isolated,
            "same-origin" => Self::SameOrigin,
            "same-origin-allow-popups" => Self::AllowPopups,
            _ => Self::Open,
        }
    }

    // whether a page with this policy stays in touch with one that it opened
    pub(crate) fn keeps(self, opened: Self, same_origin: bool) -> bool {
        match opened {
            Self::Open => matches!(self, Self::Open | Self::AllowPopups),
            _ => opened == self && same_origin,
        }
    }
}

// the other side of a pair of windows
pub(crate) struct FarSide {
    // the window of the pair, which either side calls 0
    pub(crate) window: Rc<WindowLink>,
    known: RefCell<HashMap<u64, Rc<WindowLink>>>,
    outbox: RefCell<Vec<Vec<u8>>>,
    pub(crate) policy: Cell<OpenerPolicy>,
}

pub(crate) struct OpenedWindow {
    pub(crate) far: Rc<FarSide>,
    // the window whose code opened it
    pub(crate) from: Rc<WindowLink>,
    pub(crate) request: WindowRequest,
    pub(crate) document: Option<String>,
}

impl FarSide {
    pub(crate) fn new(name: &str, opener: Option<Rc<WindowLink>>) -> Rc<Self> {
        Rc::new_cyclic(|side| Self {
            window: WindowLink::far(side.clone(), 0, name, opener),
            known: RefCell::default(),
            outbox: RefCell::default(),
            policy: Cell::default(),
        })
    }

    pub(super) fn send(&self, packet: Vec<u8>) {
        self.outbox.borrow_mut().push(packet);
    }

    pub(crate) fn outgoing(&self) -> Vec<Vec<u8>> {
        self.outbox.take()
    }

    pub(crate) fn close(&self) {
        self.window.close();
        for link in self.known.borrow().values() {
            link.close();
        }
    }

    // what the other side is told of the windows around this one
    pub(crate) fn state(&self, ours: &Rc<WindowLink>, policy: OpenerPolicy) -> Option<Vec<u8>> {
        let mut writer = StorageWriter::new();
        writer.write_u8(STATE);
        writer.write_u8(policy as u8);
        writer.write_u64(ours.id());
        self.write_window(&mut writer, &ours.top(), 0).ok()?;
        Some(writer.bytes)
    }

    fn write_window(
        &self,
        writer: &mut StorageWriter,
        link: &Rc<WindowLink>,
        depth: usize,
    ) -> io::Result<()> {
        writer.write_u64(link.id());
        writer.write_string(&link.name(), MAX_STORAGE_TEXT_BYTES, "window name")?;
        // another origin learns no more than whose page it is
        let page = link.page().map(|page| {
            if page.origin() == self.window.origin() {
                page.to_string()
            } else {
                format!("{}/", page.origin())
            }
        });
        writer.write_optional_string(page.as_deref(), MAX_STORAGE_TEXT_BYTES, "page address")?;
        let frames = match depth {
            MAX_NESTING => Vec::new(),
            _ => link.frames(),
        };
        writer.write_count(frames.len(), MAX_FRAMES, "frames")?;
        for frame in &frames {
            self.write_window(writer, frame, depth + 1)?;
        }
        Ok(())
    }

    fn read_window(
        self: &Rc<Self>,
        reader: &mut StorageReader,
        pair: u64,
        parent: Option<&Rc<WindowLink>>,
        seen: &mut HashMap<u64, Rc<WindowLink>>,
        depth: usize,
    ) -> io::Result<Rc<WindowLink>> {
        if depth > MAX_NESTING {
            return Err(storage_invalid("frames are nested too deep"));
        }
        let id = reader.read_u64()?;
        let name = reader.read_string(MAX_STORAGE_TEXT_BYTES, "window name")?;
        let page = reader.read_optional_string(MAX_STORAGE_TEXT_BYTES, "page address")?;
        let link = if id == pair {
            self.window.clone()
        } else {
            (self.known.borrow().get(&id).cloned())
                .unwrap_or_else(|| WindowLink::far(Rc::downgrade(self), id, &name, None))
        };
        link.place(
            parent,
            &name,
            page.and_then(|page| AppUrl::parse_web(&page).ok()),
        );
        seen.insert(id, link.clone());
        let frames = (0..reader.read_count(MAX_FRAMES, "frames")?)
            .map(|_| self.read_window(reader, pair, Some(&link), seen, depth + 1))
            .collect::<io::Result<Vec<_>>>()?;
        link.set_frames(frames);
        Ok(link)
    }

    // takes what the other side sent to our window of the pair, and answers whether it asks for
    // that window to close
    pub(crate) fn receive(
        self: &Rc<Self>,
        packet: &[u8],
        ours: &Rc<WindowLink>,
    ) -> io::Result<bool> {
        let mut reader = StorageReader::new(packet);
        let kind = reader.read_u8()?;
        if kind == STATE {
            self.policy.set(match reader.read_u8()? {
                0 => OpenerPolicy::Open,
                1 => OpenerPolicy::AllowPopups,
                2 => OpenerPolicy::SameOrigin,
                _ => OpenerPolicy::Isolated,
            });
            let pair = reader.read_u64()?;
            let mut seen = HashMap::default();
            self.read_window(&mut reader, pair, None, &mut seen, 0)?;
            for (id, link) in self.known.replace(seen) {
                if !self.known.borrow().contains_key(&id) {
                    link.close();
                }
            }
            return Ok(false);
        }
        if kind == CLOSE {
            return Ok(true);
        }
        let to = match reader.read_u64()? {
            0 => Some(ours.clone()),
            id => ours.top().find(id),
        };
        match kind {
            MESSAGE => {
                let from = reader.read_u64()?;
                let target = reader.read_optional_string(MAX_STORAGE_TEXT_BYTES, "origin")?;
                let origin = reader.read_string(MAX_STORAGE_TEXT_BYTES, "origin")?;
                let value =
                    read_clone_value(&mut reader, &mut CloneReadContext::new(MAX_CLONE_BYTES), 0)?;
                let source = (self.known.borrow().get(&from).cloned())
                    .unwrap_or_else(|| self.window.clone());
                if let Some(to) = to {
                    to.take_message(Message::plain(value), target, origin, source);
                }
            }
            NAVIGATE => {
                let url = reader.read_string(MAX_STORAGE_TEXT_BYTES, "page address")?;
                let referrer = reader.read_string(MAX_STORAGE_TEXT_BYTES, "referrer")?;
                if AppUrl::parse_web(&url).is_ok_and(|url| url.is_web()) {
                    ours.send_to(url, referrer);
                }
            }
            _ => return Err(storage_invalid("unknown window packet")),
        }
        Ok(false)
    }

    pub(super) fn message(
        to: u64,
        from: u64,
        target: Option<&str>,
        origin: &str,
        value: &CloneValue,
    ) -> io::Result<Vec<u8>> {
        let mut writer = StorageWriter::new();
        writer.write_u8(MESSAGE);
        writer.write_u64(to);
        writer.write_u64(from);
        writer.write_optional_string(target, MAX_STORAGE_TEXT_BYTES, "origin")?;
        writer.write_string(origin, MAX_STORAGE_TEXT_BYTES, "origin")?;
        write_clone_value(&mut writer, value, 0)?;
        Ok(writer.bytes)
    }

    pub(super) fn navigate(&self, url: &str, referrer: &str) {
        let mut writer = StorageWriter::new();
        writer.write_u8(NAVIGATE);
        writer.write_u64(0);
        let written = writer
            .write_string(url, MAX_STORAGE_TEXT_BYTES, "page address")
            .and_then(|()| writer.write_string(referrer, MAX_STORAGE_TEXT_BYTES, "referrer"));
        if written.is_ok() {
            self.send(writer.bytes);
        }
    }

    pub(super) fn ask_to_close(&self) {
        self.send(vec![CLOSE]);
    }
}

pub(super) type FarPlace = (Weak<FarSide>, u64);

impl ScriptRuntime {
    // lets window.open hand back the windows it opens
    pub(crate) fn hand_back_windows(&mut self, handed: bool) {
        self.hands_back_windows = handed;
    }

    pub(crate) fn take_opened_windows(&mut self) -> Vec<OpenedWindow> {
        std::mem::take(&mut self.opened_windows)
    }

    pub(crate) fn take_close_request(&mut self) -> bool {
        std::mem::take(&mut self.close_requested)
    }

    pub(super) fn opener_window(&self) -> Value {
        (self.link.opener()).map_or(Value::Null, |opener| self.window_of(&opener))
    }

    pub(super) fn open_window(&mut self, arguments: &[Value]) -> Result<Value, ScriptError> {
        let mut texts = [String::new(), String::new(), String::new()];
        for (text, argument) in texts.iter_mut().zip(arguments) {
            if !matches!(argument, Value::Undefined) {
                *text = self.coerce_string(argument.clone())?;
            }
        }
        let [reference, name, features] = texts;
        let reference = reference.trim().to_string();
        let blank = reference.is_empty() || reference == "about:blank";
        if let Some(window) = self.standing_window(&name) {
            if !blank {
                self.send_window(&window, reference)?;
            }
            return Ok(window);
        }
        let features: Vec<(String, String)> = features
            .to_ascii_lowercase()
            .split([',', ' '])
            .filter(|feature| !feature.is_empty())
            .map(|feature| match feature.split_once('=') {
                Some((name, value)) => (name.to_string(), value.to_string()),
                None => (feature.to_string(), "yes".to_string()),
            })
            .collect();
        let feature = |wanted: &str| {
            let found = features.iter().find(|(name, _)| name == wanted);
            found.map(|(_, value)| value.as_str())
        };
        let on = |name: &str| feature(name).is_some_and(|value| !matches!(value, "no" | "0"));
        let number = |name: &str, other: &str| {
            let value = feature(name).or_else(|| feature(other))?;
            value.parse::<f64>().ok().filter(|value| value.is_finite())
        };
        let size = number("width", "innerwidth").zip(number("height", "innerheight"));
        let size = size.filter(|(width, height)| *width >= 1.0 && *height >= 1.0);
        let size = size.map(|(width, height)| Size {
            width: width as f32,
            height: height as f32,
        });
        let at = number("left", "screenx").zip(number("top", "screeny"));
        let at = at.map(|(left, top)| (left as f32, top as f32));
        let popup = feature("popup").map_or(size.is_some(), |_| on("popup"));
        if !self.hands_back_windows || on("noopener") || on("noreferrer") {
            if !blank {
                let place = match popup {
                    true => OpenIn::Popup { size, at },
                    false => OpenIn::Tab,
                };
                self.open_apart(reference, place, self.script_frame());
            }
            return Ok(Value::Null);
        }
        if !name.is_empty() {
            if let Some(owner) = self.frame_named(&name) {
                if !reference.is_empty() {
                    self.navigate_frame_address(owner, &reference, None)?;
                }
                return Ok(Value::Object(self.frame_windows[&owner].window.clone()));
            }
            let known = (self.named_windows.iter())
                .find(|link| link.name() == name && !link.is_closed())
                .cloned();
            if let Some(known) = known {
                if !blank {
                    self.navigate_link(&known, &reference, self.script_frame())?;
                }
                return Ok(self.window_of(&known));
            }
        }
        let base = (self.script_base()).unwrap_or_else(|| self.location.borrow().clone());
        let url = match base.resolve(&reference) {
            _ if blank => "about:blank".to_string(),
            Ok(url) if url.is_web() => url.to_string(),
            _ => return Ok(Value::Null),
        };
        if !self.may_open_window(self.script_frame()) {
            return Ok(Value::Null);
        }
        let from = self.running_link();
        let name = match name.to_ascii_lowercase().as_str() {
            "_blank" => String::new(),
            _ => name,
        };
        self.has_proxies = true;
        let far = FarSide::new(&name, Some(from.clone()));
        let window = far.window.clone();
        if !name.is_empty() {
            self.named_windows.retain(|link| !link.is_closed());
            self.named_windows.push(window.clone());
        }
        let request = WindowRequest {
            url,
            name,
            popup,
            size,
            at,
        };
        self.opened_windows.push(OpenedWindow {
            far,
            from,
            request,
            document: self.navigation_document(self.script_frame()),
        });
        Ok(self.window_of(&window))
    }

    // whether a target is for a new window, as it names none there is
    pub(super) fn opens_apart(&self, target: &str) -> bool {
        let target = target.trim();
        let stays = ["", "_self", "_parent", "_top"];
        self.web_mode
            && !stays.iter().any(|name| target.eq_ignore_ascii_case(name))
            && self.frame_named(target).is_none()
    }

    // opens the page a link or a form of that target leads to. the new one gets to know this one
    // unless rel says no, or the target is _blank and rel does not ask for it
    pub(super) fn open_target(
        &mut self,
        node: NodeId,
        url: String,
        target: &str,
    ) -> Result<(), ScriptError> {
        let rel = self
            .with_element(node, |element| element.attr("rel").map(str::to_lowercase))
            .flatten()
            .unwrap_or_default();
        let says = |wanted: &str| rel.split_ascii_whitespace().any(|word| word == wanted);
        let blank = target.trim().eq_ignore_ascii_case("_blank");
        let alone = says("noopener") || says("noreferrer") || (blank && !says("opener"));
        let frame = self.frame_of_node(node);
        if alone || !AppUrl::parse_web(&url).is_ok_and(|url| url.is_web()) {
            self.open_apart(url, OpenIn::Tab, frame);
            return Ok(());
        }
        let realm = frame.and_then(|owner| self.frame_realm(owner)).unwrap_or(0);
        let arguments = [url, target.trim().to_string()].map(|text| Value::String(text.into()));
        self.with_realm(realm, |runtime| runtime.open_window(&arguments))?;
        Ok(())
    }

    // the window of the code that runs
    pub(super) fn running_link(&self) -> Rc<WindowLink> {
        match self.script_frame() {
            Some(owner) => self.frame_windows[&owner].link.clone(),
            None => self.link.clone(),
        }
    }

    // browsers show alert and its like for the site in the address bar alone, not for what it
    // embeds from elsewhere
    pub(super) fn may_ask_the_user(&mut self) -> bool {
        let sandbox = self.running_link().sandbox();
        self.unless_sandboxed(sandbox.modals, "a dialog", "allow-modals")
            && !self.link.is_embedded_elsewhere()
    }

    // the window that one of the reserved names stands for, seen from the code that runs
    fn standing_window(&self, name: &str) -> Option<Value> {
        let own = self.running_link();
        let link = match name.to_ascii_lowercase().as_str() {
            "_self" => own,
            "_parent" => own.parent().unwrap_or(own),
            "_top" => own.top(),
            _ => return None,
        };
        Some(self.window_of(&link))
    }

    fn send_window(&mut self, window: &Value, reference: String) -> Result<(), ScriptError> {
        let location = self.get_property(window, "location")?;
        self.set_property(&location, "href", Value::String(reference.into()), true)
    }

    pub(super) fn frame_named(&self, name: &str) -> Option<NodeId> {
        let document = self.document.borrow();
        self.frame_windows.iter().find_map(|(&owner, frame)| {
            (document.frame_hosts.contains(&owner) && frame.link.has_name(name)).then_some(owner)
        })
    }
}
