// a message is cloned when posted and arrives from a task as a message event

use super::object::{JsObject, ObjectClass, ObjectHandle, PRIVATE_PREFIX, Property};
use super::realm::{Builder, Native};
use super::remote::MessageTarget;
use super::*;
use std::collections::VecDeque;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Mutex, MutexGuard, PoisonError};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum PortMember {
    PostMessage,
    Start,
    Close,
}

pub(super) struct PortInterfaces {
    pub(super) prototype: ObjectHandle,
}

pub(super) fn create(
    build: &Builder,
    event_target: &ObjectHandle,
    object_prototype: &ObjectHandle,
    globals: &mut Vec<(&'static str, Value)>,
) -> PortInterfaces {
    let prototype = new_object(JsObject::with_prototype(
        Some(event_target.clone()),
        ObjectClass::Ordinary,
    ));
    for (name, member, length) in [
        ("postMessage", PortMember::PostMessage, 1),
        ("start", PortMember::Start, 0),
        ("close", PortMember::Close, 0),
    ] {
        let function = build.function(Native::Port(member), name, length);
        prototype.borrow_mut().define(
            name.to_string(),
            Property {
                enumerable: true,
                ..Property::data(Value::Object(function))
            },
        );
    }
    prototype.borrow_mut().define(
        symbol_key!(toStringTag).to_string(),
        Property::hidden(Value::String("MessagePort".into())),
    );
    let port = build.constructor(Native::PortConstructor, "MessagePort", 0, &prototype);
    globals.push(("MessagePort", Value::Object(port)));
    let channel_prototype = new_object(JsObject::with_prototype(
        Some(object_prototype.clone()),
        ObjectClass::Ordinary,
    ));
    channel_prototype.borrow_mut().define(
        symbol_key!(toStringTag).to_string(),
        Property::hidden(Value::String("MessageChannel".into())),
    );
    super::records::define_attributes(
        build,
        &channel_prototype,
        "MessageChannel",
        &["port1", "port2"],
    );
    let channel = build.constructor(
        Native::MessageChannelConstructor,
        "MessageChannel",
        0,
        &channel_prototype,
    );
    globals.push(("MessageChannel", Value::Object(channel)));
    PortInterfaces { prototype }
}

// a cloned value and the ports and offscreen canvases handed over with it
pub(super) struct Message {
    cluster: Option<Arc<()>>,
    value: CloneValue,
    ports: Vec<PortEnd>,
    canvases: Vec<offscreen::MovedCanvas>,
}

impl Message {
    pub(super) fn plain(value: CloneValue) -> Self {
        Self {
            value,
            cluster: None,
            ports: Vec::new(),
            canvases: Vec::new(),
        }
    }

    // the value of a message that hands nothing over with it
    pub(super) fn into_plain(self) -> Option<CloneValue> {
        (self.ports.is_empty() && self.canvases.is_empty()).then_some(self.value)
    }
}

impl Message {
    // the message as bytes for another process, and the ports it hands over
    pub(super) fn pack(self) -> io::Result<(Vec<u8>, Vec<PortEnd>)> {
        if !self.canvases.is_empty() {
            return Err(storage_invalid("a canvas cannot leave its process"));
        }
        let mut writer = StorageWriter::new();
        writer.hands = true;
        write_clone_value(&mut writer, &self.value, 0)?;
        Ok((writer.bytes, self.ports))
    }

    pub(super) fn unpack(bytes: &[u8], ports: Vec<PortEnd>) -> io::Result<Self> {
        let mut context = CloneReadContext::new(MAX_CLONE_BYTES);
        context.hands = ports.len();
        let value = read_clone_value(&mut StorageReader::new(bytes), &mut context, 0)?;
        Ok(Self {
            ports,
            ..Self::plain(value)
        })
    }
}

// a port whose other end is in another process: what is posted to it goes there
pub(super) struct BridgedPort(PortEnd);

impl BridgedPort {
    pub(super) fn new(end: PortEnd, waker: Option<crate::bridge::Waker>) -> Self {
        end.own().home = Some(Home {
            runtime: ELSEWHERE,
            id: 0,
            waker,
        });
        Self(end)
    }

    // a stand-in for the end that stayed there, and the end that came here
    pub(super) fn open(waker: Option<crate::bridge::Waker>) -> (Self, PortEnd) {
        let [near, far] = PortEnd::pair();
        (Self::new(near, waker), far)
    }

    pub(super) fn take(&self) -> Vec<Message> {
        self.0.own().queue.drain(..).collect()
    }

    pub(super) fn is_closed(&self) -> bool {
        self.0.peer().closed
    }

    pub(super) fn give(&self, message: Message) {
        let home = {
            let mut peer = self.0.peer();
            if peer.closed {
                return;
            }
            peer.queue.push_back(message);
            peer.home.clone()
        };
        Home::wake(home);
    }
}

// the runtime of ports that live in no runtime of this process
const ELSEWHERE: u64 = u64::MAX;

// the runtime and object a port lives in, and how to wake that runtime
#[derive(Clone)]
struct Home {
    runtime: u64,
    id: u32,
    waker: Option<crate::bridge::Waker>,
}

impl Home {
    fn wake(home: Option<Self>) {
        if let Some(waker) = home.and_then(|home| home.waker) {
            waker();
        }
    }
}

#[derive(Default)]
struct Side {
    queue: VecDeque<Message>,
    // nothing while the port is on its way somewhere
    home: Option<Home>,
    closed: bool,
}

// one end of a channel, whose two ends may live on different threads
pub(super) struct PortEnd {
    sides: Arc<[Mutex<Side>; 2]>,
    side: usize,
}

impl PortEnd {
    pub(super) fn pair() -> [Self; 2] {
        let sides = Arc::new([Mutex::default(), Mutex::default()]);
        [0, 1].map(|side| Self {
            sides: sides.clone(),
            side,
        })
    }

    fn own(&self) -> MutexGuard<'_, Side> {
        self.sides[self.side]
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
    }

    fn peer(&self) -> MutexGuard<'_, Side> {
        self.sides[1 - self.side]
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
    }
}

impl Drop for PortEnd {
    fn drop(&mut self) {
        let unheard = {
            let mut own = self.own();
            own.closed = true;
            std::mem::take(&mut own.queue)
        };
        drop(unheard);
        // the other end's owner may let go of it now
        let home = self.peer().home.clone();
        Home::wake(home);
    }
}

struct Port {
    // nothing once the port was closed or handed over
    end: Option<PortEnd>,
    started: bool,
}

enum Destination {
    Port(u32),
    // the last field of each is the frame that sent it, or none for the page
    Window(Message, Option<(NodeId, u32)>),
    Frame(NodeId, u32, Message, Option<(NodeId, u32)>),
    // from a window that runs apart, for the page or one of its frames
    Posted {
        frame: Option<(NodeId, u32)>,
        message: Message,
        origin: String,
        source: Rc<super::remote::WindowLink>,
    },
}

pub(super) struct Ports {
    // tells this runtime's ports from those of other threads
    runtime: u64,
    open: HashMap<u32, Port>,
    inbox: VecDeque<Destination>,
}

impl Default for Ports {
    fn default() -> Self {
        static RUNTIMES: AtomicU64 = AtomicU64::new(0);
        Self {
            runtime: RUNTIMES.fetch_add(1, Ordering::Relaxed),
            open: HashMap::default(),
            inbox: VecDeque::new(),
        }
    }
}

impl Ports {
    pub(super) fn prune(&mut self, live: impl Fn(&u32) -> bool) {
        self.open.retain(|id, _| live(id));
    }

    pub(super) fn is_open(&self, id: u32) -> bool {
        self.end(id).is_some()
    }

    fn end(&self, id: u32) -> Option<&PortEnd> {
        self.open.get(&id)?.end.as_ref()
    }

    // the port at the other end, when it lives in this runtime too
    fn local_peer(&self, end: &PortEnd) -> Option<u32> {
        let peer = end.peer();
        let home = peer.home.as_ref().filter(|_| !peer.closed)?;
        (home.runtime == self.runtime).then_some(home.id)
    }
}

pub(super) enum Posting {
    Clone,
    Port(u32),
    Window(Option<u32>),
    Other,
}

impl ScriptRuntime {
    // clones a message and takes what its transfer list hands over
    pub(super) fn outgoing_message(
        &mut self,
        value: Option<&Value>,
        transfer: Option<&Value>,
        posting: Posting,
    ) -> Result<Message, ScriptError> {
        let items = self.transfer_buffers(transfer, matches!(posting, Posting::Clone))?;
        let ports: Vec<u32> = items
            .iter()
            .filter_map(|item| match item {
                TransferItem::Port(id) => Some(*id),
                _ => None,
            })
            .collect();
        if let Posting::Port(source) = posting
            && ports.contains(&source)
        {
            return Err(data_clone_error(
                "the transfer list contains the source port",
            ));
        }
        let canvases: Vec<NodeId> = items
            .iter()
            .filter_map(|item| match item {
                TransferItem::Canvas(node) => Some(*node),
                _ => None,
            })
            .collect();
        let reaches = match posting {
            Posting::Window(frame) => self.window_isolated(frame),
            _ => true,
        };
        let context = self.message_context();
        let (value, shared) = serialize_message(
            value.unwrap_or(&Value::Undefined),
            CloneContext {
                ports: ports.clone(),
                canvases: canvases.clone(),
                allow_shared: context.allow_shared && reaches,
                ..context
            },
        )?;
        self.detach_buffers(items)?;
        let ports = ports
            .into_iter()
            .filter_map(|id| self.release_port(id))
            .collect();
        let canvases = canvases
            .into_iter()
            .map(|node| self.release_canvas(node))
            .collect();
        Ok(Message {
            cluster: shared.then(|| self.policy.cluster.clone()),
            value,
            ports,
            canvases,
        })
    }

    // the message's value here, and the ports that came with it
    pub(super) fn incoming_message(
        &mut self,
        message: Message,
    ) -> Result<(Value, Vec<Value>), ScriptError> {
        let ports: Vec<Value> = message
            .ports
            .into_iter()
            .map(|end| Value::Object(self.adopt_port(end)))
            .collect();
        let mut handed = ports.clone();
        for canvas in message.canvases {
            handed.push(self.adopt_canvas(canvas));
        }
        let value = match message.value {
            CloneValue::Graph { nodes, root } => into_graph_value(nodes, *root, &handed)?,
            value => value.into_value()?,
        };
        Ok((value, ports))
    }

    fn window_isolated(&self, frame: Option<u32>) -> bool {
        frame
            .and_then(|id| self.frame_by_target(id))
            .map_or(self.policy.isolated, |frame| {
                frame.link.policy.borrow().isolated
            })
    }

    pub(super) fn receive_message(
        &mut self,
        target: events::ListenerTarget,
        message: Message,
        origin: Option<String>,
        source: Option<Value>,
    ) -> Result<(), ScriptError> {
        if let Some(cluster) = &message.cluster {
            let allowed = match target {
                events::ListenerTarget::Object(id) => self.window_isolated(Some(id)),
                _ => self.policy.isolated,
            };
            if !allowed || !Arc::ptr_eq(cluster, &self.policy.cluster) {
                self.fire(
                    target,
                    "messageerror",
                    events::HostEventFields {
                        origin,
                        source,
                        ..events::HostEventFields::default()
                    },
                )?;
                return Ok(());
            }
        }
        let (value, ports) = self.incoming_message(message)?;
        let fields = events::HostEventFields {
            value: Some(value),
            ports,
            origin,
            source,
            ..events::HostEventFields::default()
        };
        self.fire(target, "message", fields)?;
        Ok(())
    }

    pub(super) fn adopt_port(&mut self, end: PortEnd) -> ObjectHandle {
        let object = self.new_event_target(self.intrinsics.ports.prototype.clone());
        let ObjectClass::EventTarget(id) = object.borrow().class else {
            unreachable!("new_event_target makes event targets")
        };
        end.own().home = Some(Home {
            runtime: self.ports.runtime,
            id,
            waker: self.socket_waker(),
        });
        let peer = self.ports.local_peer(&end);
        self.ports.open.insert(
            id,
            Port {
                end: Some(end),
                started: false,
            },
        );
        // each port keeps the other alive, and both go once a page can reach neither
        if let Some(peer) = peer
            && let Some(other) = self.live_target(peer)
        {
            let key = format!("{PRIVATE_PREFIX}peer");
            for (from, to) in [(&object, &other), (&other, &object)] {
                from.borrow_mut()
                    .define(key.clone(), Property::hidden(Value::Object(to.clone())));
            }
            self.hold_port(peer);
        }
        object
    }

    // takes a port's end from it, to close it or to hand it over
    fn release_port(&mut self, id: u32) -> Option<PortEnd> {
        let end = self.ports.open.get_mut(&id)?.end.take()?;
        end.own().home = None;
        self.held_targets.remove(&id);
        if let Some(peer) = self.ports.local_peer(&end) {
            self.hold_port(peer);
        }
        Some(end)
    }

    // a started port stays alive while a message waits in it or another thread may post to it
    fn hold_port(&mut self, id: u32) {
        let held = self
            .ports
            .open
            .get(&id)
            .filter(|port| port.started)
            .and_then(|port| port.end.as_ref())
            .is_some_and(|end| {
                let waiting = !end.own().queue.is_empty();
                let closed = end.peer().closed;
                waiting || (!closed && self.ports.local_peer(end).is_none())
            });
        if !held {
            self.held_targets.remove(&id);
        } else if let Some(object) = self.live_target(id) {
            self.held_targets.insert(id, object);
        }
    }

    // messages wait in a port until it is started, by name or by setting onmessage
    pub(super) fn start_port(&mut self, id: u32) {
        let Some(port) = self.ports.open.get_mut(&id) else {
            return;
        };
        if std::mem::replace(&mut port.started, true) {
            return;
        }
        let waiting = port.end.as_ref().map_or(0, |end| end.own().queue.len());
        for _ in 0..waiting {
            self.queue_delivery(Destination::Port(id));
        }
        self.hold_port(id);
    }

    fn queue_delivery(&mut self, destination: Destination) {
        self.ports.inbox.push_back(destination);
        self.schedule_native_task(Native::PortDeliver);
    }

    // a fresh channel holds two ports, each posting to the other
    pub(super) fn construct_message_channel(
        &mut self,
        new_target: Value,
    ) -> Result<Value, ScriptError> {
        let channel_prototype = match new_target {
            Value::Object(_) => self.prototype_from_constructor(&new_target)?,
            _ => return Err(self.type_error("MessageChannel needs new")),
        };
        let ports = PortEnd::pair().map(|end| self.adopt_port(end));
        let ports = ["port1", "port2"].into_iter().zip(ports.map(Value::Object));
        Ok(self.make_record("MessageChannel", channel_prototype, ports))
    }

    pub(super) fn call_port(
        &mut self,
        member: PortMember,
        this: Value,
        arguments: Vec<Value>,
    ) -> Result<Value, ScriptError> {
        let Some(id) = self.port_id(&this) else {
            return Err(self.type_error("Illegal invocation"));
        };
        match member {
            PortMember::Start => self.start_port(id),
            // the other end still hears what was posted before
            PortMember::Close => {
                let end = self.release_port(id);
                let peer = end.as_ref().and_then(|end| self.ports.local_peer(end));
                drop(end);
                if let Some(peer) = peer {
                    self.hold_port(peer);
                }
            }
            PortMember::PostMessage => {
                if arguments.is_empty() {
                    return Err(self.type_error(
                        "Failed to execute 'postMessage' on 'MessagePort': 1 argument required, but only 0 present.",
                    ));
                }
                let message =
                    self.outgoing_message(arguments.first(), arguments.get(1), Posting::Port(id))?;
                self.post_to_peer(id, message);
            }
        }
        Ok(Value::Undefined)
    }

    pub(super) fn port_id(&self, value: &Value) -> Option<u32> {
        let Value::Object(object) = value else {
            return None;
        };
        match object.borrow().class {
            ObjectClass::EventTarget(id) if self.ports.open.contains_key(&id) => Some(id),
            _ => None,
        }
    }

    fn post_to_peer(&mut self, id: u32, message: Message) {
        let Some(end) = self.ports.end(id) else {
            return;
        };
        // a port posted through its own channel has no one left to hear it
        if message
            .ports
            .iter()
            .any(|port| Arc::ptr_eq(&port.sides, &end.sides))
        {
            return;
        }
        let home = {
            let mut peer = end.peer();
            if peer.closed {
                return;
            }
            peer.queue.push_back(message);
            peer.home.clone()
        };
        match home {
            Some(home) if home.runtime == self.ports.runtime => {
                let peer = self.ports.open.get(&home.id);
                if peer.is_some_and(|port| port.started) {
                    self.queue_delivery(Destination::Port(home.id));
                    self.hold_port(home.id);
                }
            }
            home => Home::wake(home),
        }
    }

    // fires the oldest message waiting in a started port
    fn deliver_to_port(&mut self, id: u32) -> Result<(), ScriptError> {
        let message = self
            .ports
            .open
            .get(&id)
            .filter(|port| port.started)
            .and_then(|port| port.end.as_ref())
            .and_then(|end| end.own().queue.pop_front());
        let Some(message) = message else {
            return Ok(());
        };
        let heard = self.receive_message(events::ListenerTarget::Object(id), message, None, None);
        self.hold_port(id);
        heard
    }

    // messages other threads posted; those from this one have tasks of their own
    pub(super) fn pump_ports(&mut self) -> Result<usize, ScriptError> {
        let mut waiting: Vec<(u32, usize)> = self
            .ports
            .open
            .iter()
            .filter(|(_, port)| port.started)
            .filter_map(|(id, port)| {
                let end = port.end.as_ref()?;
                let count = end.own().queue.len();
                let peer = end.peer();
                let foreign = peer
                    .home
                    .as_ref()
                    .is_none_or(|home| home.runtime != self.ports.runtime);
                (foreign && (count > 0 || peer.closed)).then_some((*id, count))
            })
            .collect();
        waiting.sort_unstable();
        let mut heard = 0;
        for (id, count) in waiting {
            for _ in 0..count {
                self.deliver_to_port(id)?;
                self.drain_microtasks()?;
                heard += 1;
            }
            self.hold_port(id);
        }
        Ok(heard)
    }

    pub(super) fn post_window_message(
        &mut self,
        arguments: &[Value],
        frame: Option<(NodeId, u32)>,
    ) -> Result<Value, ScriptError> {
        let (target, transfer) = self.message_target(arguments)?;
        let own = self.location.borrow().origin().to_owned();
        let matches = match target {
            Some(MessageTarget::Origin(origin)) => origin == own && own != "null",
            _ => true,
        };
        let message = self.outgoing_message(
            arguments.first(),
            transfer.as_ref(),
            Posting::Window(frame.map(|(_, id)| id)),
        )?;
        // a message for another origin is dropped, as a browser drops it
        if matches {
            let sender = self.frame_of_realm(self.active_realm);
            if let Some(page) = self.content_parent.upgrade() {
                let window = |target: Option<(NodeId, u32)>| match target {
                    Some((owner, id)) if self.live_frame_target(owner, id) => {
                        Some(self.frame_windows[&owner].page_window())
                    }
                    Some(_) => None,
                    None => Some(page.clone()),
                };
                if let (Some(recipient), Some(source)) = (window(frame), window(sender)) {
                    recipient.take_message(message, Some(own.clone()), own, source);
                }
                return Ok(Value::Undefined);
            }
            self.queue_delivery(match frame {
                Some((node, id)) => Destination::Frame(node, id, message, sender),
                None => Destination::Window(message, sender),
            });
        }
        Ok(Value::Undefined)
    }

    // the origin a message is for, none where it names none or the sender's own, and what the
    // message hands over
    pub(super) fn message_target(
        &mut self,
        arguments: &[Value],
    ) -> Result<(Option<MessageTarget>, Option<Value>), ScriptError> {
        let options = arguments.get(1).map(Value::resolve);
        let (target, transfer) = match &options {
            Some(Value::String(origin)) => (Some(origin.to_string()), arguments.get(2)),
            Some(Value::Object(object)) => {
                let origin = match object.borrow().get("targetOrigin") {
                    Some(Value::String(origin)) => Some(origin.to_string()),
                    _ => None,
                };
                (origin, options.as_ref())
            }
            _ => (None, arguments.get(2)),
        };
        let target = match target.as_deref().map(str::trim) {
            None | Some("/") => None,
            Some("*") => Some(MessageTarget::Any),
            Some(origin) => match crate::weburl::Url::parse(origin, None) {
                Some(url) => Some(MessageTarget::Origin(url.origin())),
                None => {
                    return Err(self.throw_value(dom_exception(
                        "SyntaxError",
                        &format!(
                            "Failed to execute 'postMessage' on 'Window': Invalid target origin '{origin}' in a call to 'postMessage'."
                        ),
                    )));
                }
            },
        };
        Ok((target, transfer.cloned()))
    }

    pub(super) fn queue_from_link(
        &mut self,
        frame: Option<(NodeId, u32)>,
        message: Message,
        origin: String,
        source: Rc<super::remote::WindowLink>,
    ) {
        self.queue_delivery(Destination::Posted {
            frame,
            message,
            origin,
            source,
        });
    }

    pub(super) fn deliver_port_messages(&mut self) -> Result<Value, ScriptError> {
        let origin = self.location.borrow().origin().to_string();
        match self.ports.inbox.pop_front() {
            Some(Destination::Port(id)) => self.deliver_to_port(id)?,
            Some(Destination::Window(message, sender)) => {
                let source = self.sender_window(sender);
                self.receive_message(
                    events::ListenerTarget::Window,
                    message,
                    Some(origin),
                    Some(source),
                )?;
            }
            Some(Destination::Frame(owner, id, message, sender))
                if self.live_frame_target(owner, id) =>
            {
                let source = self.sender_window(sender);
                self.receive_message(
                    events::ListenerTarget::Object(id),
                    message,
                    Some(origin),
                    Some(source),
                )?;
            }
            Some(Destination::Posted {
                frame,
                message,
                origin,
                source,
            }) if frame.is_none_or(|(owner, id)| self.live_frame_target(owner, id)) => {
                let target = frame.map_or(events::ListenerTarget::Window, |(_, id)| {
                    events::ListenerTarget::Object(id)
                });
                let source = self.window_of(&source);
                self.receive_message(target, message, Some(origin), Some(source))?;
            }
            _ => {}
        }
        self.drain_microtasks()?;
        Ok(Value::Undefined)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn page() -> ScriptRuntime {
        let document = crate::dom::Document::parse("<p></p>").expect("document");
        ScriptRuntime::new(Rc::new(RefCell::new(document)))
    }

    #[test]
    fn a_port_moves_with_the_messages_waiting_in_it() {
        let mut runtime = page();
        runtime
            .execute(
                r#"
                const carrier = new MessageChannel(), cargo = new MessageChannel();
                cargo.port1.postMessage("early");
                carrier.port2.onmessage = (event) => {
                    const [port] = event.ports;
                    console.log(event.data.port === port, event.data.again === port,
                        port instanceof MessagePort, port === cargo.port2,
                        Object.isFrozen(event.ports), event.ports === event.ports);
                    port.onmessage = (event) => {
                        console.log("moved", event.data, event.ports.length);
                        port.postMessage("reply");
                    };
                };
                cargo.port1.onmessage = (event) => console.log("back", event.data);
                carrier.port1.postMessage(
                    { port: cargo.port2, again: cargo.port2 }, [cargo.port2]);
                cargo.port2.onmessage = () => console.log("the old port heard it");
                cargo.port1.postMessage("late");
                const copy = structuredClone(carrier.port1, { transfer: [carrier.port1] });
                console.log(copy instanceof MessagePort, copy !== carrier.port1);
                "#,
            )
            .expect("script");
        for _ in 0..8 {
            runtime.advance_time(1).expect("tasks");
        }
        assert_eq!(
            runtime.logs(),
            [
                "true true",
                "true true true false true true",
                "moved early 0",
                "moved late 0",
                "back reply",
                "back reply"
            ]
        );
    }

    #[test]
    fn a_port_waits_until_it_is_started() {
        let mut runtime = page();
        runtime
            .execute(
                r#"
                const { port1, port2 } = new MessageChannel();
                port2.addEventListener("message", (event) => console.log(event.data));
                port1.postMessage("one");
                port1.postMessage("two");
                port1.close();
                "#,
            )
            .expect("script");
        runtime.advance_time(5).expect("tasks");
        assert!(runtime.logs().is_empty());
        runtime.execute("port2.start()").expect("script");
        for _ in 0..3 {
            runtime.advance_time(1).expect("tasks");
        }
        assert_eq!(runtime.logs(), ["one", "two"]);
    }

    #[test]
    fn a_port_that_cannot_move_is_refused() {
        let mut runtime = page();
        runtime
            .execute(
                r#"
                const { port1, port2 } = new MessageChannel();
                const attempt = (name, run) => {
                    try { run(); console.log(name, "ran"); }
                    catch (error) { console.log(name, error.name); }
                };
                attempt("untransferred", () => postMessage(port1, "*"));
                attempt("source", () => port1.postMessage(1, [port1]));
                attempt("twice", () => postMessage(1, "*", [port1, port1]));
                attempt("target", () => port1.postMessage(1, [port2]));
                attempt("gone", () => postMessage(1, "*", [port2]));
                attempt("stored", () => history.pushState(port1, ""));
                attempt("event", () => new MessageEvent("message", { ports: [1] }));
                const event = new MessageEvent("message", { ports: [port1] });
                console.log(event.ports[0] === port1, Object.isFrozen(event.ports),
                    new MessageEvent("message").ports.length);
                "#,
            )
            .expect("script");
        assert_eq!(
            runtime.logs(),
            [
                "untransferred DataCloneError",
                "source DataCloneError",
                "twice DataCloneError",
                "target ran",
                "gone DataCloneError",
                "stored DataCloneError",
                "event TypeError",
                "true true 0"
            ]
        );
    }

    #[test]
    fn an_unreachable_port_pair_is_collected() {
        let mut runtime = page();
        runtime
            .execute(
                r#"
                for (let i = 0; i < 20; i++) {
                    const { port1, port2 } = new MessageChannel();
                    port2.onmessage = () => port2;
                    port1.postMessage(i);
                }
                const kept = (() => {
                    const { port1, port2 } = new MessageChannel();
                    port2.onmessage = (event) => console.log("kept", event.data);
                    return port1;
                })();
                "#,
            )
            .expect("script");
        for _ in 0..30 {
            runtime.advance_time(1).expect("tasks");
        }
        runtime.collect_garbage();
        runtime.prune_event_targets();
        assert_eq!(runtime.ports.open.len(), 2);
        runtime.execute("kept.postMessage(1)").expect("script");
        runtime.advance_time(1).expect("tasks");
        assert_eq!(runtime.logs(), ["kept 1"]);
    }

    #[test]
    fn ports_post_to_each_other_and_a_page_to_itself() {
        let document =
            crate::dom::Document::parse(r#"<html><body><p id="status"></p></body></html>"#)
                .expect("document should parse");
        let document = Rc::new(RefCell::new(document));
        let mut runtime = ScriptRuntime::new(document.clone());
        runtime
            .execute(
                r##"
                const seen = [];
                const show = () => (document.getElementById("status").textContent = seen.join("|"));
                const { port1, port2 } = new MessageChannel();
                port2.onmessage = (event) => {
                    seen.push("port2:" + event.data.n, event.constructor.name, event.origin === "");
                    port2.postMessage("back");
                };
                port1.addEventListener("message", (event) => {
                    seen.push("port1:" + event.data);
                    port1.close();
                    port2.postMessage("after close");
                    show();
                });
                port1.start();
                const sent = { n: 1 };
                port1.postMessage(sent);
                sent.n = 2;
                addEventListener("message", (event) => {
                    seen.push("window:" + event.data, event.origin, event.source === window);
                    show();
                });
                postMessage("hi", "*");
                postMessage("elsewhere", "https://other.example");
                window.postMessage("own", "https://app.ceri.invalid");
                try { postMessage("x", "not a url"); } catch (error) { seen.push(error.name); }
                seen.push(String(new MessageChannel()), port1 instanceof EventTarget);
                show();
                "##,
            )
            .expect("script should run");
        for _ in 0..4 {
            runtime.advance_time(1).expect("message tasks should run");
        }
        let status = document.borrow().find_element_by_id("status").unwrap();
        assert_eq!(
            document.borrow().element_text_content(status).as_deref(),
            Some(
                "SyntaxError|[object MessageChannel]|true|port2:1|MessageEvent|true|window:hi|https://app.ceri.invalid|true|window:own|https://app.ceri.invalid|true|port1:back"
            )
        );
    }
}
