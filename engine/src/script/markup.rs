// DOMParser, which parses markup into a document of its own beside the page's, and
// XMLSerializer, which writes a node back out as markup

use super::object::{JsObject, ObjectClass, ObjectHandle, Property, new_object};
use super::operations::is_primitive;
use super::realm::{Builder, Native};
use super::*;
use crate::dom::{Doctype, NodeKind};

#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum MarkupMember {
    Parser,
    ParseFromString,
    Serializer,
    SerializeToString,
    CreateHtmlDocument,
    CreateDocument,
    CreateDocumentType,
    HasFeature,
    ParseUnsafe,
}

pub(super) fn create(
    build: &Builder,
    object_prototype: &ObjectHandle,
    globals: &mut Vec<(&'static str, Value)>,
) {
    for (name, constructor, method, method_name, length) in [
        (
            "DOMParser",
            MarkupMember::Parser,
            MarkupMember::ParseFromString,
            "parseFromString",
            2,
        ),
        (
            "XMLSerializer",
            MarkupMember::Serializer,
            MarkupMember::SerializeToString,
            "serializeToString",
            1,
        ),
    ] {
        let prototype = new_object(JsObject::with_prototype(
            Some(object_prototype.clone()),
            ObjectClass::Ordinary,
        ));
        let function = build.function(Native::Markup(method), method_name, length);
        prototype.borrow_mut().define(
            method_name.to_string(),
            Property::hidden(Value::Object(function)),
        );
        prototype.borrow_mut().define(
            symbol_key!(toStringTag).to_string(),
            Property {
                writable: false,
                ..Property::hidden(Value::String(name.into()))
            },
        );
        let constructor = build.constructor(Native::Markup(constructor), name, 0, &prototype);
        globals.push((name, Value::Object(constructor)));
    }
}

impl ScriptRuntime {
    pub(super) fn construct_markup(&mut self, new_target: Value) -> Result<Value, ScriptError> {
        let prototype = self.prototype_from_constructor(&new_target)?;
        Ok(Value::Object(new_object(JsObject::with_prototype(
            Some(prototype),
            ObjectClass::Ordinary,
        ))))
    }

    pub(super) fn call_markup(
        &mut self,
        member: MarkupMember,
        this: Value,
        arguments: Vec<Value>,
    ) -> Result<Value, ScriptError> {
        let first = arguments.first().cloned().unwrap_or(Value::Undefined);
        match member {
            MarkupMember::Parser | MarkupMember::Serializer => {
                Err(self.type_error("Failed to construct: Please use the 'new' operator"))
            }
            _ if is_primitive(&this) => Err(self.type_error("Illegal invocation")),
            MarkupMember::ParseFromString => {
                let source = self.coerce_string(first)?;
                let kind =
                    self.coerce_string(arguments.get(1).cloned().unwrap_or(Value::Undefined))?;
                let html = match kind.as_str() {
                    "text/html" => true,
                    "text/xml" | "application/xml" | "application/xhtml+xml" | "image/svg+xml" => {
                        false
                    }
                    _ => {
                        return Err(self.type_error(format!(
                            "Failed to execute 'parseFromString' on 'DOMParser': The provided value '{kind}' is not a valid enum value of type DOMParserSupportedType."
                        )));
                    }
                };
                let root = if html {
                    self.document.borrow_mut().parse_inert_document(&source)
                } else {
                    let parsed = self.parse_xml(&source, &kind)?;
                    self.hold_xml(parsed, None)
                };
                Ok(self.node_value(root))
            }
            MarkupMember::ParseUnsafe => {
                if arguments.is_empty() {
                    let failed = "Failed to execute 'parseHTMLUnsafe' on 'Document'";
                    return Err(self.too_few_arguments(failed, 1, 0));
                }
                let source = self.coerce_string(first)?;
                let root = self.document.borrow_mut().parse_inert_document(&source);
                self.attach_declared_shadows(root);
                Ok(self.node_value(root))
            }
            MarkupMember::SerializeToString => {
                let node = match first.resolve() {
                    Value::Element(handle) => handle.id,
                    Value::Document => self.document_node(),
                    _ => {
                        return Err(self.type_error(
                            "Failed to execute 'serializeToString' on 'XMLSerializer': parameter 1 is not of type 'Node'.",
                        ));
                    }
                };
                Ok(Value::String(
                    self.with_xml(|view| view.serialize(node)).into(),
                ))
            }
            MarkupMember::CreateHtmlDocument => {
                let title = match first {
                    Value::Undefined => None,
                    other => Some(self.coerce_string(other)?),
                };
                let source = if title.is_some() {
                    "<!doctype html><html><head><title></title></head><body></body></html>"
                } else {
                    "<!doctype html><html><head></head><body></body></html>"
                };
                let root = self.document.borrow_mut().parse_inert_document(source);
                if let Some(title) = title {
                    let mut doc = self.document.borrow_mut();
                    let title_id = doc.descendants(root).find(|&id| {
                        doc.element(id)
                            .is_some_and(|element| element.name == "title")
                    });
                    if let Some(title_id) = title_id {
                        let text_id = doc.create_text(title);
                        let _ = doc.append_child(title_id, text_id);
                    }
                }
                Ok(self.node_value(root))
            }
            MarkupMember::CreateDocument => {
                let ns = match first {
                    Value::Undefined | Value::Null => String::new(),
                    other => self.coerce_string(other)?,
                };
                let qname = match arguments.get(1).cloned().unwrap_or(Value::Undefined) {
                    Value::Undefined | Value::Null => String::new(),
                    other => self.coerce_string(other)?,
                };
                let (prefix, local) = super::xml::split_name(&qname);
                if !qname.is_empty() {
                    self.check_qualified_name(
                        "Failed to execute 'createDocument' on 'DOMImplementation'",
                        Some(ns.as_str()).filter(|ns| !ns.is_empty()),
                        &qname,
                    )?;
                }
                let given = arguments.get(2).unwrap_or(&Value::Null);
                let doctype = self.node_object_id(given).filter(|&node| {
                    matches!(
                        self.document.borrow().kind(node),
                        Some(NodeKind::Doctype(_))
                    )
                });
                if doctype.is_none() && !matches!(given, Value::Null | Value::Undefined) {
                    return Err(self.type_error(
                        "Failed to execute 'createDocument' on 'DOMImplementation': parameter 3 is not of type 'DocumentType'.",
                    ));
                }
                let mime = match ns.as_str() {
                    super::xml::XHTML => "application/xhtml+xml",
                    "http://www.w3.org/2000/svg" => "image/svg+xml",
                    _ => "application/xml",
                };
                let root = self.document.borrow_mut().create_document();
                let facts = super::xml::XmlDocument {
                    mime: mime.to_string(),
                    ..Default::default()
                };
                self.xml_documents.insert(root, facts);
                if let Some(doctype) = doctype {
                    self.insert_node(root, doctype, None)?;
                }
                if !qname.is_empty() {
                    let element = self.create_xml_element(Some(&ns), prefix, local);
                    let placed = self.document.borrow_mut().append_child(root, element);
                    placed.map_err(|error| self.dom_error(error))?;
                }
                Ok(self.node_value(root))
            }
            MarkupMember::CreateDocumentType => {
                let qname = self.coerce_string(first)?;
                if qname.is_empty()
                    || qname
                        .chars()
                        .any(|ch| ch.is_whitespace() || "<>&\"'".contains(ch))
                {
                    return Err(self.throw_value(dom_exception(
                        "InvalidCharacterError",
                        "Failed to execute 'createDocumentType' on 'DOMImplementation': invalid qualified name",
                    )));
                }
                let public_id = self.coerce_string(
                    arguments
                        .get(1)
                        .cloned()
                        .unwrap_or(Value::String("".into())),
                )?;
                let system_id = self.coerce_string(
                    arguments
                        .get(2)
                        .cloned()
                        .unwrap_or(Value::String("".into())),
                )?;
                let doctype = self.document.borrow_mut().create_doctype(Doctype {
                    name: qname,
                    public: public_id,
                    system: system_id,
                });
                self.note_created(doctype);
                Ok(self.node_value(doctype))
            }
            MarkupMember::HasFeature => Ok(Value::Bool(true)),
        }
    }

    // document.open, write, writeln and close, for a document a script made: what has been
    // written since it was opened is parsed again as a whole each time, which leaves the
    // tree a parser fed piece by piece would have built
    pub(super) fn write_document(
        &mut self,
        root: NodeId,
        made_by_script: bool,
        name: &str,
        arguments: &[Value],
    ) -> Result<Value, ScriptError> {
        if name == "close" {
            if let Some(source) = self.document_writes.remove(&root) {
                // the end of the markup makes the html, head and body it did without
                if self.document.borrow().document_element_of(root).is_none() {
                    self.rebuild_document(root, &source);
                }
                self.frame_document_closed(root)?;
            }
            return Ok(Value::Undefined);
        }
        let mut text = String::new();
        if name != "open" {
            for argument in arguments {
                text.push_str(&self.coerce_string(argument.clone())?);
            }
            if name == "writeln" {
                text.push('\n');
            }
        }
        if self.hold_written(root, &text)? {
            return Ok(match name {
                "open" => self.node_value(root),
                _ => Value::Undefined,
            });
        }
        // once no script of its markup is running, the page's own document is left as it is:
        // nothing here can build the page anew, and a script that goes on is worth more than
        // one that stops
        if !made_by_script {
            self.push_console_entry(
                "warn",
                format!("document.{name} does nothing on the page once its markup is read"),
            );
            return Ok(match name {
                "open" => Value::Document,
                _ => Value::Undefined,
            });
        }
        let written = self.document_writes.remove(&root);
        if name == "open" || written.is_none() {
            self.frame_document_opened(root);
        }
        let mut source = written.filter(|_| name != "open").unwrap_or_default();
        source.push_str(&text);
        if name == "open" {
            let mut document = self.document.borrow_mut();
            for child in document.children(root).to_vec() {
                document.remove(child);
            }
        } else {
            self.rebuild_document(root, &source);
        }
        let ended = source
            .to_ascii_lowercase()
            .rsplit_once("<script")
            .is_none_or(|(_, rest)| rest.contains("</script"));
        self.document_writes.insert(root, source);
        if name != "open" {
            self.run_written_scripts(root, ended)?;
        }
        Ok(match name {
            "open" => self.node_value(root),
            _ => Value::Undefined,
        })
    }

    fn rebuild_document(&mut self, root: NodeId, source: &str) {
        let mut document = self.document.borrow_mut();
        for child in document.children(root).to_vec() {
            document.remove(child);
        }
        let parsed = document.parse_document(source);
        let quirks = document.is_quirky(parsed);
        document.set_quirks(root, quirks);
        for child in document.children(parsed).to_vec() {
            document.remove(child);
            let _ = document.append_child(root, child);
        }
    }

    pub(super) fn dom_implementation_object(&self) -> Value {
        if let Some(existing) = self.dom_implementation.borrow().as_ref() {
            return existing.clone();
        }
        // the methods belong to the prototype, where a script that replaces one on the
        // object still finds the original
        let prototype = self.intrinsics.hosts["DOMImplementation"].clone();
        for (name, member, length) in [
            ("createHTMLDocument", MarkupMember::CreateHtmlDocument, 0),
            ("createDocument", MarkupMember::CreateDocument, 2),
            ("createDocumentType", MarkupMember::CreateDocumentType, 3),
            ("hasFeature", MarkupMember::HasFeature, 0),
        ] {
            let method = self.native_function(Native::Markup(member), name, length);
            prototype
                .borrow_mut()
                .define(name.to_string(), Property::data(method));
        }
        let value = self.host_object(plain_object([]), "DOMImplementation");
        *self.dom_implementation.borrow_mut() = Some(value.clone());
        value
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parsed_documents_answer_like_the_page_document() {
        let document =
            crate::dom::Document::parse(r#"<p id="out"></p>"#).expect("document should parse");
        let document = Rc::new(RefCell::new(document));
        let mut runtime = ScriptRuntime::new(document.clone());
        runtime
            .execute(
                r#"
                const parsed = new DOMParser().parseFromString("<title>Notes</title><p id='a' class='x'>one</p><p class='x'>two</p>", "text/html");
                const seen = [
                    parsed instanceof Document,
                    parsed.title,
                    parsed.body.children.length,
                    parsed.getElementById("a").textContent,
                    parsed.querySelectorAll(".x").length,
                    parsed.documentElement.tagName,
                    parsed.head.firstChild.tagName,
                    parsed.getElementById("a").ownerDocument === parsed,
                    document.getElementById("a") === null,
                ];
                const svg = new DOMParser().parseFromString("<svg xmlns='http://www.w3.org/2000/svg'><circle r='2'/></svg>", "image/svg+xml");
                seen.push(svg.documentElement.tagName, svg.querySelector("circle").getAttribute("r"));
                const made = parsed.createElement("em");
                made.textContent = "moved";
                parsed.body.append(made);
                document.getElementById("out").append(document.adoptNode(parsed.querySelector("em")));
                seen.push(new XMLSerializer().serializeToString(parsed.getElementById("a")));
                try { new DOMParser().parseFromString("", "text/plain"); } catch (error) { seen.push(error.name); }
                document.getElementById("out").setAttribute("data-seen", seen.join("|"));
                "#,
            )
            .expect("script should run");
        let out = document.borrow().find_element_by_id("out").unwrap();
        assert_eq!(
            document
                .borrow()
                .element(out)
                .and_then(|element| element.attr("data-seen")),
            Some(
                "true|Notes|2|one|2|HTML|TITLE|true|true|svg|2|<p xmlns=\"http://www.w3.org/1999/xhtml\" id=\"a\" class=\"x\">one</p>|TypeError"
            )
        );
        assert_eq!(
            document.borrow().element_text_content(out).as_deref(),
            Some("moved")
        );
    }

    #[test]
    fn dom_implementation_creates_html_xml_and_doctype_nodes() {
        let document =
            crate::dom::Document::parse(r#"<p id="out"></p>"#).expect("document should parse");
        let document = Rc::new(RefCell::new(document));
        let mut runtime = ScriptRuntime::new(document.clone());
        runtime
            .execute(
                r#"
                const impl = document.implementation;
                const d1 = impl.createHTMLDocument("Title One");
                const d2 = impl.createHTMLDocument();
                const xml = impl.createDocument("http://www.w3.org/2000/svg", "svg", null);
                const dt = impl.createDocumentType("html", "", "");
                document.getElementById("out").textContent = [
                    impl === document.implementation,
                    impl instanceof DOMImplementation,
                    impl.hasFeature("HTML", "2.0"),
                    d1 instanceof Document,
                    d1.title,
                    d2.querySelector("title") === null,
                    xml.documentElement.tagName,
                    dt instanceof DocumentType,
                    dt.name,
                    dt.nodeType,
                ].join("|");
                "#,
            )
            .expect("dom implementation script should run");
        let out = document.borrow().find_element_by_id("out").unwrap();
        assert_eq!(
            document.borrow().element_text_content(out).as_deref(),
            Some("true|true|true|true|Title One|true|svg|true|html|10")
        );
    }
}
