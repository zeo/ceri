// a drag of an element: its events, the data it carries and what a drop does by default

use super::filesystem::{dropped_file, held_file};
use super::transfer::{Access, Store, StoreHandle, Transfer, transfer_value};
use super::*;
use crate::navigation::FileSelection;

pub(super) struct Drag {
    // none for files brought from outside the page
    source: Option<NodeId>,
    store: StoreHandle,
    effect_allowed: &'static str,
    target: Option<NodeId>,
    // the target has had a dragover, which decides what a drop on it does
    asked: bool,
    operation: &'static str,
}

fn permits(effect_allowed: &str, operation: &str) -> bool {
    operation != "none"
        && (matches!(effect_allowed, "all" | "uninitialized")
            || effect_allowed.to_ascii_lowercase().contains(operation))
}

fn default_operation(effect_allowed: &str) -> &'static str {
    ["copy", "move", "link"]
        .into_iter()
        .find(|operation| permits(effect_allowed, operation))
        .unwrap_or("none")
}

impl ScriptRuntime {
    pub(crate) fn dragging(&self) -> bool {
        self.drag.is_some()
    }

    // the first address that a drag from the page carries
    pub(crate) fn dragged_link(&self) -> Option<String> {
        let drag = self.drag.as_ref().filter(|drag| drag.source.is_some())?;
        let store = drag.store.borrow();
        let list = store.text("text/uri-list")?;
        let mut lines = list.lines().map(str::trim);
        let link = lines.find(|line| !line.is_empty() && !line.starts_with('#'))?;
        Some(link.to_string())
    }

    // what letting go now would do
    pub(crate) fn drag_operation(&self) -> &'static str {
        self.drag.as_ref().map_or("none", |drag| drag.operation)
    }

    // a press that moved far enough on a draggable element: true once its drag is under way
    pub(crate) fn start_drag(
        &mut self,
        source: NodeId,
        over: Option<NodeId>,
    ) -> Result<bool, ScriptError> {
        let _heap = heap::enter(self.heap_id);
        if !self.document.borrow().is_connected(source) {
            return Ok(false);
        }
        let mut drag = Drag {
            source: Some(source),
            store: Rc::new(RefCell::new(self.default_drag_data(source))),
            effect_allowed: "uninitialized",
            target: None,
            asked: false,
            operation: "none",
        };
        let (prevented, transfer) = self.fire_drag(
            &drag,
            Some(source),
            "dragstart",
            Access::Write,
            "none",
            None,
        )?;
        if prevented {
            return Ok(false);
        }
        drag.effect_allowed = transfer.effect_allowed.get();
        self.cancel_pointer(over.unwrap_or(source))?;
        self.drag = Some(drag);
        Ok(true)
    }

    // files from outside the page, held over it
    pub(crate) fn hold_files(&mut self, paths: &[PathBuf]) {
        let files = paths.iter().filter_map(|path| held_file(path)).collect();
        self.drag_files(files);
    }

    // the files are let go, so what the page is about to read of them has to be there
    pub(crate) fn release_files(&mut self, paths: &[PathBuf]) {
        let _heap = heap::enter(self.heap_id);
        let mut files = Vec::new();
        for path in paths {
            match dropped_file(path) {
                Ok(file) => files.push(file),
                Err(reason) => self.push_console_entry("error", reason),
            }
        }
        self.drag_files(files);
    }

    // the same for files that the host read
    pub(crate) fn release_selections(
        &mut self,
        selections: Vec<Result<FileSelection, NavigationError>>,
    ) {
        let _heap = heap::enter(self.heap_id);
        let mut files = Vec::new();
        for selection in selections {
            match selection {
                Ok(file) => files.push(FileData {
                    bytes: file.bytes().to_vec(),
                    mime_type: file.mime_type().to_string(),
                    name: file.name().to_string(),
                    last_modified: file.last_modified(),
                }),
                Err(error) => self.push_console_entry("error", error.to_string()),
            }
        }
        self.drag_files(files);
    }

    fn drag_files(&mut self, files: Vec<FileData>) {
        let mut store = Store::default();
        for file in files {
            store.add_file(Rc::new(file));
        }
        if store.files().is_empty() {
            self.drag = None;
        } else if let Some(drag) = &self.drag {
            drag.store.replace(store);
        } else {
            self.active_node = None;
            self.set_pointer_button(0, true);
            self.drag = Some(Drag {
                source: None,
                store: Rc::new(RefCell::new(store)),
                effect_allowed: "all",
                target: None,
                asked: false,
                operation: "none",
            });
        }
    }

    pub(crate) fn drag_to(&mut self, hit: Option<NodeId>) -> Result<(), ScriptError> {
        let _heap = heap::enter(self.heap_id);
        let Some(mut drag) = self.drag.take() else {
            return Ok(());
        };
        self.fire_drag(&drag, drag.source, "drag", Access::Types, "none", None)?;
        self.move_drag(&mut drag, hit)?;
        self.drag = Some(drag);
        Ok(())
    }

    // the button let go, over a text control with the offset its text would go to; answers
    // whether the page took what was dropped
    pub(crate) fn drop_drag(
        &mut self,
        hit: Option<NodeId>,
        caret: Option<(NodeId, usize)>,
    ) -> Result<bool, ScriptError> {
        let _heap = heap::enter(self.heap_id);
        let Some(mut drag) = self.drag.take() else {
            return Ok(false);
        };
        if self.drag_target(hit) != drag.target {
            self.move_drag(&mut drag, hit)?;
        }
        if !drag.asked {
            self.move_drag(&mut drag, hit)?;
        }
        let Some(target) = drag.target.filter(|_| drag.operation != "none") else {
            self.abandon_drag(drag)?;
            return Ok(false);
        };
        let (prevented, _) = self.fire_drag(
            &drag,
            Some(target),
            "drop",
            Access::Read,
            drag.operation,
            None,
        )?;
        self.set_pointer_button(0, false);
        if !prevented && self.takes_drop(&drag, target) {
            let text = drag.store.borrow().text("text/plain").map(str::to_string);
            let text = text.unwrap_or_default();
            if let Some((node, offset)) = caret.filter(|&(node, _)| node == target) {
                self.drop_text(node, offset, &text)?;
            } else if let Some((host, _)) = self.editing_host(target) {
                if let Some((node, offset)) = caret {
                    self.drop_in_host(host, Boundary { node, offset }, &text)?;
                }
            } else if self.is_file_input(target) {
                let mut files = drag.store.borrow().files();
                if !self
                    .with_element(target, |input| input.attr("multiple").is_some())
                    .unwrap_or_default()
                {
                    files.truncate(1);
                }
                if self.choose_files(target, files) {
                    self.fire_files_chosen(target)?;
                }
            }
        }
        self.fire_drag(
            &drag,
            drag.source,
            "dragend",
            Access::Types,
            drag.operation,
            None,
        )?;
        Ok(true)
    }

    // the page was asked about the place the drag is over and has no use for it
    pub(crate) fn drag_refused(&self) -> bool {
        self.drag
            .as_ref()
            .is_some_and(|drag| drag.asked && drag.operation == "none")
    }

    pub(crate) fn cancel_drag(&mut self) -> Result<(), ScriptError> {
        let _heap = heap::enter(self.heap_id);
        match self.drag.take() {
            Some(drag) => self.abandon_drag(drag),
            None => Ok(()),
        }
    }

    fn abandon_drag(&mut self, drag: Drag) -> Result<(), ScriptError> {
        self.set_pointer_button(0, false);
        self.fire_drag(&drag, drag.source, "drag", Access::Types, "none", None)?;
        if let Some(target) = drag.target {
            self.fire_drag(
                &drag,
                Some(target),
                "dragleave",
                Access::Types,
                "none",
                None,
            )?;
        }
        self.fire_drag(&drag, drag.source, "dragend", Access::Types, "none", None)?;
        Ok(())
    }

    fn drag_target(&self, hit: Option<NodeId>) -> Option<NodeId> {
        let document = self.document.borrow();
        hit.and_then(|node| match document.element(node) {
            Some(_) => Some(node),
            None => document.parent_element(node),
        })
    }

    // enters a new target, or asks the one it is still over what a drop would do
    fn move_drag(&mut self, drag: &mut Drag, hit: Option<NodeId>) -> Result<(), ScriptError> {
        let hit = self.drag_target(hit);
        let offered = default_operation(drag.effect_allowed);
        if hit != drag.target {
            let left = std::mem::replace(&mut drag.target, hit);
            drag.asked = false;
            drag.operation = "none";
            if hit.is_some() {
                self.fire_drag(drag, hit, "dragenter", Access::Types, offered, left)?;
            }
            if left.is_some() {
                self.fire_drag(drag, left, "dragleave", Access::Types, "none", hit)?;
                return Ok(());
            }
        }
        let Some(target) = hit else {
            return Ok(());
        };
        let (prevented, transfer) =
            self.fire_drag(drag, hit, "dragover", Access::Types, offered, None)?;
        drag.asked = true;
        let wanted = if prevented {
            transfer.drop_effect.get()
        } else if self.takes_drop(drag, target) {
            "copy"
        } else {
            "none"
        };
        drag.operation = if permits(drag.effect_allowed, wanted) {
            wanted
        } else {
            "none"
        };
        Ok(())
    }

    // a field takes text and a file input files, where no handler says otherwise
    fn takes_drop(&self, drag: &Drag, node: NodeId) -> bool {
        let store = drag.store.borrow();
        let takes = if self.is_file_input(node) {
            !store.files().is_empty()
        } else {
            (self.editing_host(node).is_some()
                || (self.is_selection_control(node) && !self.is_readonly(node)))
                && store.text("text/plain").is_some()
        };
        takes && !self.is_disabled(node) && permits(drag.effect_allowed, "copy")
    }

    fn is_file_input(&self, node: NodeId) -> bool {
        self.input_type(node).as_deref() == Some("file")
    }

    pub(super) fn fire_files_chosen(&mut self, node: NodeId) -> Result<(), ScriptError> {
        self.fire_value_input(node)?;
        self.dispatch_event(node, "change")?;
        Ok(())
    }

    // an event at a node that left the document is not fired; the transfer is what its
    // handlers left in it
    fn fire_drag(
        &mut self,
        drag: &Drag,
        node: Option<NodeId>,
        name: &str,
        access: Access,
        drop_effect: &'static str,
        related: Option<NodeId>,
    ) -> Result<(bool, Rc<Transfer>), ScriptError> {
        // a target sees every effect allowed where the source named none
        let effect_allowed = match (name, drag.effect_allowed) {
            ("dragenter" | "dragover", "uninitialized") => "all",
            (_, allowed) => allowed,
        };
        let transfer = Rc::new(Transfer::of_drag(
            drag.store.clone(),
            access,
            drop_effect,
            effect_allowed,
        ));
        let Some(node) = node.filter(|&node| self.document.borrow().is_connected(node)) else {
            return Ok((false, transfer));
        };
        let fields = HostEventFields {
            value: Some(transfer_value(&transfer)),
            related_target: Some(self.optional_node_value(related)),
            ..HostEventFields::default()
        };
        let outcome = self.fire(ListenerTarget::Node(node), name, fields);
        transfer.expire();
        let outcome = outcome?;
        self.drain_microtasks()?;
        Ok((outcome.default_prevented, transfer))
    }

    // what a link or an image carries before dragstart's handlers change it
    fn default_drag_data(&self, source: NodeId) -> Store {
        let mut data = Store::default();
        let document = self.document.borrow();
        let address = |node: NodeId, name: &str| {
            let value = document.element(node)?.attr(name)?.to_string();
            let resolved = self.resolve_document_url(&value)?.to_string();
            Some((value, resolved))
        };
        let markup = |name: &str, value: &str, resolved: &str| {
            let quoted = |text: &str| {
                let text = text.replace('&', "&amp;").replace('"', "&quot;");
                format!("{name}=\"{text}\"")
            };
            document
                .outer_html(source)
                .replacen(&quoted(value), &quoted(resolved), 1)
        };
        match document
            .element(source)
            .map(|element| element.name.as_str())
        {
            Some("a") => {
                if let Some((value, link)) = address(source, "href") {
                    data.set_text("text/uri-list", link.clone());
                    data.set_text("text/plain", link.clone());
                    data.set_text("text/html", markup("href", &value, &link));
                }
            }
            Some("img") => {
                if let Some((value, picture)) = address(source, "src") {
                    let link = document
                        .ancestors(source)
                        .filter(|&node| document.element(node).is_some_and(|a| a.name == "a"))
                        .find_map(|node| address(node, "href"));
                    let html = markup("src", &value, &picture);
                    data.set_text("text/uri-list", link.map_or(picture, |(_, link)| link));
                    data.set_text("text/html", html);
                }
            }
            _ => {}
        }
        data
    }
}

#[cfg(test)]
mod tests {
    use crate::ResourceBundle;
    use crate::host::{EngineHost, InputEvent, PointerButton};
    use crate::navigation::Browser;

    const PAGE: &str = r#"<style>body{margin:0}div,p,a{display:block;height:40px;margin:0}input{display:block;box-sizing:border-box;width:300px;height:40px;margin:0;padding:0;border:0}</style>
        <div id="s" draggable="true">source</div><div id="t">target</div><div id="u">other</div><input id="v" value="abcdefgh"><a id="l" href="/x?a=1&amp;b=2">link</a>
        <script>
        const id = (node) => node ? node.id || node.nodeName : "-";
        const note = (e) => {
            const d = e.dataTransfer;
            const data = d ? `[${d.dropEffect} ${d.effectAllowed} b${e.buttons} r:${id(e.relatedTarget)} ${e.clientX},${e.clientY} c${+e.cancelable} ${d.types} ${d.getData("text")} ${d.items.length}]` : "";
            console.log(e.type + "@" + id(e.target) + data);
        };
        for (const type of "dragstart drag dragenter dragover dragleave drop dragend pointercancel pointermove pointerup click beforeinput input".split(" "))
            document.addEventListener(type, note);
        </script>"#;

    fn page(script: &str) -> EngineHost {
        let html = format!("{PAGE}<script>{script}</script>");
        let mut resources = ResourceBundle::default();
        resources
            .insert("/index.html", "text/html", html.into_bytes())
            .expect("page");
        let mut host = EngineHost::new(
            Browser::new(resources),
            crate::Size {
                width: 320.0,
                height: 240.0,
            },
        );
        host.navigate("https://app.ceri.invalid/").expect("page");
        host
    }

    // presses at the first point, moves over the rest and lets go at the last
    fn drag(host: &mut EngineHost, points: &[(f32, f32)]) -> String {
        carry(host, points);
        let &(x, y) = points.last().expect("a point");
        let button = PointerButton::Primary;
        send(host, InputEvent::PointerUp { x, y, button });
        send(host, InputEvent::Click { x, y });
        logs(host)
    }

    fn carry(host: &mut EngineHost, points: &[(f32, f32)]) {
        let (x, y) = points[0];
        let button = PointerButton::Primary;
        send(host, InputEvent::PointerDown { x, y, button });
        for &(x, y) in &points[1..] {
            send(host, InputEvent::PointerMove { x, y });
        }
    }

    fn send(host: &mut EngineHost, event: InputEvent) {
        host.input(event).expect("input");
    }

    fn logs(host: &mut EngineHost) -> String {
        host.browser_mut().console_logs().join("\n")
    }

    #[test]
    fn a_drop_puts_its_text_into_an_editing_host() {
        let mut host = page(
            r#"s.ondragstart = (e) => e.dataTransfer.setData("text", "XY");
            t.innerHTML = "<div id=h contenteditable>abcd</div>";
            for (const type of ["beforeinput", "input"])
                h.addEventListener(type, (e) => console.log([type, e.inputType, e.data, e.dataTransfer.getData("text")].join()));"#,
        );
        host.browser_mut()
            .evaluate_script("var at = h.getBoundingClientRect(); 0")
            .expect("layout");
        let y = host
            .browser_mut()
            .evaluate_script("String(at.y + 8)")
            .expect("place")
            .parse()
            .expect("number");
        let said = drag(&mut host, &[(10.0, 10.0), (20.0, 10.0), (1.0, y), (0.5, y)]);
        for told in ["beforeinput", "input"] {
            assert!(
                said.contains(&format!("\n{told},insertFromDrop,,XY\n")),
                "{said}"
            );
        }
        assert_eq!(
            host.browser_mut()
                .evaluate_script("document.activeElement.id + h.textContent")
                .expect("text"),
            "hXYabcd"
        );
    }

    #[test]
    fn a_drag_fires_its_events_in_order_and_drops_where_dragover_was_prevented() {
        let mut host = page(
            r#"s.ondragstart = (e) => e.dataTransfer.setData("text", "hi");
            t.ondragover = t.ondrop = (e) => { e.preventDefault(); e.dataTransfer.setData("text", "no"); };"#,
        );
        assert_eq!(
            drag(
                &mut host,
                &[(10.0, 10.0), (20.0, 10.0), (20.0, 50.0), (21.0, 50.0)]
            ),
            "pointermove@s\n\
             dragstart@s[none uninitialized b1 r:- 10,10 c1 text/plain hi 1]\n\
             pointercancel@s\n\
             drag@s[none uninitialized b1 r:- 20,10 c1 text/plain  1]\n\
             dragenter@s[copy all b1 r:- 20,10 c1 text/plain  1]\n\
             dragover@s[copy all b1 r:- 20,10 c1 text/plain  1]\n\
             drag@s[none uninitialized b1 r:- 20,50 c1 text/plain  1]\n\
             dragenter@t[copy all b1 r:s 20,50 c1 text/plain  1]\n\
             dragleave@s[none uninitialized b1 r:t 20,50 c0 text/plain  1]\n\
             drag@s[none uninitialized b1 r:- 21,50 c1 text/plain  1]\n\
             dragover@t[copy all b1 r:- 21,50 c1 text/plain  1]\n\
             drop@t[copy uninitialized b1 r:- 21,50 c1 text/plain hi 1]\n\
             dragend@s[copy uninitialized b0 r:- 21,50 c0 text/plain  1]"
        );
    }

    #[test]
    fn a_drop_nothing_asked_for_or_of_an_effect_not_allowed_is_refused() {
        for script in [
            "t.ondragenter = (e) => e.preventDefault();",
            r#"s.ondragstart = (e) => e.dataTransfer.effectAllowed = "copy";
            t.ondragover = (e) => { e.preventDefault(); e.dataTransfer.dropEffect = "move"; };"#,
        ] {
            let mut host = page(script);
            let seen = drag(&mut host, &[(10.0, 10.0), (20.0, 50.0), (21.0, 50.0)]);
            let last: Vec<_> = seen
                .lines()
                .rev()
                .take(3)
                .map(|line| line.split(" b0").next().unwrap_or(line))
                .collect();
            assert!(!seen.contains("drop@"), "{seen}");
            assert!(
                last[0].starts_with("dragend@s[none")
                    && last[1].starts_with("dragleave@t[none")
                    && last[2].starts_with("drag@s[none"),
                "{seen}"
            );
        }
    }

    #[test]
    fn a_prevented_dragstart_leaves_the_pointer_to_the_page() {
        let mut host = page("s.ondragstart = (e) => e.preventDefault();");
        let seen = drag(&mut host, &[(10.0, 10.0), (20.0, 10.0), (25.0, 10.0)]);
        assert!(
            !seen.contains("pointercancel") && !seen.contains("dragend"),
            "{seen}"
        );
        assert!(
            seen.ends_with("pointermove@s\npointerup@s\nclick@s"),
            "{seen}"
        );
    }

    #[test]
    fn text_dropped_on_a_field_goes_in_at_the_point_and_stays_selected() {
        let start = r#"s.ondragstart = (e) => e.dataTransfer.setData("text/plain", "hi");"#;
        let state =
            "console.log(v.value, v.selectionStart, v.selectionEnd, document.activeElement.id)";
        let mut host = page(start);
        let seen = drag(&mut host, &[(10.0, 10.0), (1.0, 140.0), (0.0, 140.0)]);
        assert!(
            seen.contains("\nbeforeinput@v\ninput@v\ndragend@s[copy"),
            "{seen}"
        );
        host.browser_mut().evaluate_script(state).expect("state");
        assert!(
            logs(&mut host).ends_with("hiabcdefgh 0 2 v"),
            "{}",
            logs(&mut host)
        );

        for refusal in [
            "v.readOnly = true;",
            "v.ondrop = (e) => e.preventDefault();",
            r#"s.addEventListener("dragstart", (e) => e.dataTransfer.effectAllowed = "move");"#,
        ] {
            let mut host = page(&format!("{start}{refusal}"));
            drag(&mut host, &[(10.0, 10.0), (1.0, 140.0), (0.0, 140.0)]);
            host.browser_mut().evaluate_script(state).expect("state");
            assert!(
                logs(&mut host).contains("\nabcdefgh "),
                "{refusal}: {}",
                logs(&mut host)
            );
        }
    }

    #[test]
    fn files_held_over_the_page_are_read_by_it_once_they_are_let_go() {
        let folder = std::env::temp_dir().join(format!("ceri-drop-{}", std::process::id()));
        std::fs::create_dir_all(folder.join("inner")).expect("folder");
        std::fs::write(folder.join("a.txt"), "words").expect("file");
        std::fs::write(folder.join("b.png"), "picture").expect("file");
        let paths = ["a.txt", "b.png", "inner"]
            .map(|name| folder.join(name))
            .to_vec();
        let mut host = page(
            r#"t.ondragover = (e) => { e.preventDefault(); console.log("held", e.dataTransfer.files.length, e.dataTransfer.items[1].type, e.dataTransfer.items[1].getAsFile()); };
            t.ondrop = async (e) => { const [a, b] = e.dataTransfer.files; console.log("files", a.name, a.type, b.size, await a.text()); };
            v.type = "file"; v.onchange = () => console.log("chosen", v.files.length, v.files[0].name);"#,
        );
        let over = |x, y| InputEvent::FilesOver {
            x,
            y,
            paths: paths.clone(),
        };
        let dropped = |x, y| InputEvent::FilesDropped {
            x,
            y,
            paths: paths.clone(),
        };
        send(&mut host, over(10.0, 50.0));
        send(&mut host, dropped(10.0, 50.0));
        assert_eq!(
            logs(&mut host),
            "dragenter@t[copy all b1 r:- 10,50 c1 Files  2]\n\
             held 0 image/png null\n\
             dragover@t[copy all b1 r:- 10,50 c1 Files  2]\n\
             files a.txt text/plain 7 words\n\
             drop@t[copy all b1 r:- 10,50 c1 Files  2]"
        );
        send(&mut host, dropped(10.0, 130.0));
        assert!(
            logs(&mut host).ends_with("input@v\nchosen 1 a.txt"),
            "{}",
            logs(&mut host)
        );

        let taken = |host: &mut EngineHost, x, y| {
            host.input(over(x, y)).expect("over");
            host.input(dropped(x, y)).expect("drop").handled
        };
        assert!(taken(&mut host, 10.0, 130.0));
        assert!(!taken(&mut host, 10.0, 10.0));

        send(&mut host, over(10.0, 50.0));
        send(&mut host, InputEvent::FilesLeft);
        assert!(
            logs(&mut host).ends_with("dragleave@t[none all b0 r:- 10,50 c0 Files  2]"),
            "{}",
            logs(&mut host)
        );
        std::fs::remove_dir_all(&folder).expect("cleanup");
    }

    #[test]
    fn a_host_that_reads_files_itself_hands_over_what_was_dropped() {
        use crate::{FileSelection, NavigationError};

        struct Reader;
        impl crate::FilePicker for Reader {
            fn pick_files(
                &self,
                _request: &crate::FilePickerRequest,
            ) -> Result<Option<Vec<FileSelection>>, NavigationError> {
                Ok(None)
            }

            fn read_dropped(
                &self,
                path: &std::path::Path,
            ) -> Option<Result<FileSelection, NavigationError>> {
                let name = path.file_name()?.to_str()?;
                Some(match name {
                    "a.txt" => FileSelection::new(name, "text/plain", "handed over", 5),
                    _ => Err(NavigationError::Refused(format!("{name} stays closed"))),
                })
            }
        }

        let script = r#"t.ondragover = (e) => e.preventDefault();
            t.ondrop = async (e) => { const [a, b] = e.dataTransfer.files; console.log("files", a.name, a.type, a.lastModified, b, await a.text()); };"#;
        let mut resources = ResourceBundle::default();
        let html = format!("{PAGE}<script>{script}</script>");
        resources
            .insert("/index.html", "text/html", html.into_bytes())
            .expect("page");
        let mut host = EngineHost::new(
            Browser::new(resources).with_file_picker(std::rc::Rc::new(Reader)),
            crate::Size {
                width: 320.0,
                height: 240.0,
            },
        );
        host.navigate("https://app.ceri.invalid/").expect("page");
        // neither is there on disk
        let paths = ["a.txt", "b.txt"].map(|name| std::path::Path::new("nowhere").join(name));
        send(
            &mut host,
            InputEvent::FilesDropped {
                x: 10.0,
                y: 50.0,
                paths: paths.to_vec(),
            },
        );
        let seen = logs(&mut host);
        assert!(
            seen.contains("files a.txt text/plain 5 undefined handed over"),
            "{seen}"
        );
        let entries = host.browser_mut().take_console_logs();
        assert!(
            entries.contains(&("error".to_string(), "b.txt stays closed".to_string())),
            "{entries:?}"
        );
    }

    #[test]
    fn a_link_carries_its_address_and_markup() {
        let mut host = page(
            r#"l.ondragstart = (e) => { for (const type of e.dataTransfer.types) console.log(type, e.dataTransfer.getData(type)); };"#,
        );
        carry(&mut host, &[(10.0, 170.0), (20.0, 170.0)]);
        // the window hears of it too, wherever the pointer goes
        let away = host
            .input(InputEvent::PointerMove { x: 20.0, y: -30.0 })
            .unwrap();
        assert_eq!(
            away.dragged.as_deref(),
            Some("https://app.ceri.invalid/x?a=1&b=2")
        );
        let seen = logs(&mut host);
        assert!(
            seen.contains(
                "text/uri-list https://app.ceri.invalid/x?a=1&b=2\n\
                 text/plain https://app.ceri.invalid/x?a=1&b=2\n\
                 text/html <a id=\"l\" href=\"https://app.ceri.invalid/x?a=1&amp;b=2\">link</a>"
            ),
            "{seen}"
        );
    }

    #[test]
    fn escape_ends_a_drag_without_a_drop_and_its_release_is_no_click() {
        let mut host = page(
            r#"t.ondragover = (e) => e.preventDefault(); document.onkeydown = () => console.log("key");"#,
        );
        carry(&mut host, &[(10.0, 10.0), (20.0, 50.0)]);
        let key = "Escape".to_string();
        send(&mut host, InputEvent::KeyDown { key });
        let (x, y, button) = (20.0, 50.0, PointerButton::Primary);
        send(&mut host, InputEvent::PointerUp { x, y, button });
        send(&mut host, InputEvent::Click { x, y });
        let seen = logs(&mut host);
        assert!(
            seen.contains("\ndragleave@t[none") && !seen.contains("key") && !seen.contains("drop@"),
            "{seen}"
        );
        assert!(
            seen.lines()
                .last()
                .is_some_and(|line| line.starts_with("dragend@s[none")),
            "{seen}"
        );
        send(&mut host, InputEvent::PointerDown { x, y, button });
        send(&mut host, InputEvent::PointerUp { x, y, button });
        send(&mut host, InputEvent::Click { x, y });
        assert!(
            logs(&mut host).ends_with("pointerup@t\nclick@t"),
            "{}",
            logs(&mut host)
        );
    }

    #[test]
    fn a_transfer_kept_past_its_event_is_empty() {
        let mut host = page(
            r#"let kept; s.ondragstart = (e) => { kept = e.dataTransfer; kept.setData("text", "hi"); };"#,
        );
        carry(&mut host, &[(10.0, 10.0), (20.0, 10.0)]);
        host.browser_mut()
            .evaluate_script(
                r#"kept.setData("text", "x"); console.log("kept", kept.types.length, kept.items.length, "[" + kept.getData("text") + "]")"#,
            )
            .expect("script");
        assert!(
            logs(&mut host).ends_with("kept 0 0 []"),
            "{}",
            logs(&mut host)
        );
    }

    #[test]
    fn a_source_removed_in_mid_drag_still_drops() {
        let mut host = page(
            "t.ondragenter = () => s.remove(); document.ondragover = (e) => e.preventDefault();",
        );
        // the target moves up into the source's place
        let seen = drag(
            &mut host,
            &[(10.0, 10.0), (20.0, 50.0), (20.0, 10.0), (21.0, 10.0)],
        );
        assert!(
            seen.contains("drop@t[copy") && !seen.contains("dragend"),
            "{seen}"
        );
    }
}
