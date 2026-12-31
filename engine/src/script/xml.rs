// XML documents: a strict parser that reports errors as libxml2 words them, the serializer behind
// XMLSerializer, and what the node store cannot hold about an XML node (its prefix, a namespace
// other than HTML, SVG and MathML, and whether text is a CDATA section or a comment an instruction)

use super::*;
use crate::dom::{Attributes, Doctype, Document, Element, Namespace, NodeKind};

pub(super) const XHTML: &str = "http://www.w3.org/1999/xhtml";
pub(super) const XML: &str = "http://www.w3.org/XML/1998/namespace";
pub(super) const XMLNS: &str = "http://www.w3.org/2000/xmlns/";
const XLINK: &str = "http://www.w3.org/1999/xlink";

const DEPTH_LIMIT: usize = 5000;
const EXPANSION_LIMIT: usize = 10_000_000;

#[derive(Clone, Debug, Default)]
pub(super) struct XmlDocument {
    pub(super) mime: String,
    pub(super) url: Option<String>,
    pub(super) version: Option<String>,
    pub(super) encoding: Option<String>,
    pub(super) standalone: Option<bool>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) enum XmlNode {
    Element {
        prefix: Option<Rc<str>>,
        namespace: Option<Rc<str>>,
    },
    Cdata,
    Instruction(String),
}

pub(super) type XmlNodes = HashMap<NodeId, XmlNode>;
pub(super) type XmlDocuments = HashMap<NodeId, XmlDocument>;

pub(super) struct Parsed {
    pub(super) root: NodeId,
    pub(super) nodes: Vec<(NodeId, XmlNode)>,
    pub(super) facts: XmlDocument,
    pub(super) malformed: bool,
}

struct Fault {
    at: usize,
    message: String,
}

pub(super) fn is_name_start(ch: char) -> bool {
    matches!(ch, ':' | '_' | 'A'..='Z' | 'a'..='z' | '\u{c0}'..='\u{d6}' | '\u{d8}'..='\u{f6}'
        | '\u{f8}'..='\u{2ff}' | '\u{370}'..='\u{37d}' | '\u{37f}'..='\u{1fff}'
        | '\u{200c}'..='\u{200d}' | '\u{2070}'..='\u{218f}' | '\u{2c00}'..='\u{2fef}'
        | '\u{3001}'..='\u{d7ff}' | '\u{f900}'..='\u{fdcf}' | '\u{fdf0}'..='\u{fffd}'
        | '\u{10000}'..='\u{effff}')
}

fn is_name_char(ch: char) -> bool {
    is_name_start(ch)
        || matches!(ch, '-' | '.' | '0'..='9' | '\u{b7}' | '\u{300}'..='\u{36f}' | '\u{203f}'..='\u{2040}')
}

pub(super) fn is_name(text: &str) -> bool {
    text.starts_with(is_name_start) && text.chars().all(is_name_char)
}

fn is_xml_char(ch: char) -> bool {
    matches!(ch, '\t' | '\n' | '\r' | ' '..='\u{fffd}' | '\u{10000}'..)
}

fn is_space(ch: char) -> bool {
    matches!(ch, ' ' | '\t' | '\n' | '\r')
}

struct Reader<'a> {
    text: &'a str,
    at: usize,
    // where the reference stands whose replacement text this reads
    outer: Option<usize>,
}

impl<'a> Reader<'a> {
    fn rest(&self) -> &'a str {
        &self.text[self.at..]
    }

    fn peek(&self) -> Option<char> {
        self.rest().chars().next()
    }

    fn eat(&mut self, token: &str) -> bool {
        let found = self.rest().starts_with(token);
        if found {
            self.at += token.len();
        }
        found
    }

    fn take_while(&mut self, keep: impl Fn(char) -> bool) -> &'a str {
        let rest = self.rest();
        let end = rest.find(|ch| !keep(ch)).unwrap_or(rest.len());
        self.at += end;
        &rest[..end]
    }

    fn skip_space(&mut self) -> bool {
        !self.take_while(is_space).is_empty()
    }

    fn name(&mut self) -> Option<&'a str> {
        self.peek()
            .is_some_and(is_name_start)
            .then(|| self.take_while(is_name_char))
    }

    fn quoted(&mut self) -> Option<&'a str> {
        let quote = self.peek().filter(|ch| matches!(ch, '"' | '\''))?;
        let rest = &self.rest()[1..];
        let end = rest.find(quote)?;
        self.at += end + 2;
        Some(&rest[..end])
    }

    fn position(&self) -> usize {
        self.outer.unwrap_or(self.at)
    }

    fn fault<T>(&self, message: impl Into<String>) -> Result<T, Fault> {
        Err(Fault {
            at: self.position(),
            message: message.into(),
        })
    }
}

struct Open {
    node: NodeId,
    name: String,
    at: usize,
    scope: usize,
}

type Scope = Vec<(Option<String>, String)>;

struct Parser<'a> {
    document: &'a mut Document,
    source: &'a str,
    root: NodeId,
    nodes: Vec<(NodeId, XmlNode)>,
    facts: XmlDocument,
    open: Vec<Open>,
    scope: Scope,
    pending: String,
    entities: HashMap<String, Rc<str>>,
    defaults: HashMap<String, Vec<(String, String)>>,
    active: Vec<String>,
    expanded: usize,
}

fn in_scope<'a>(scope: &'a [(Option<String>, String)], prefix: Option<&str>) -> Option<&'a str> {
    if prefix == Some("xml") {
        return Some(XML);
    }
    scope
        .iter()
        .rev()
        .find(|(known, _)| known.as_deref() == prefix)
        .map(|(_, uri)| uri.as_str())
}

pub(super) fn split_name(name: &str) -> (Option<&str>, &str) {
    match name.split_once(':') {
        Some((prefix, local)) if !prefix.is_empty() && !local.is_empty() => (Some(prefix), local),
        _ => (None, name),
    }
}

// an element as the node store holds it, with what the store has no room for
pub(super) fn element(
    namespace: Option<&str>,
    prefix: Option<&str>,
    local: &str,
    attrs: Attributes,
) -> (Element, XmlNode) {
    let namespace = namespace.filter(|uri| !uri.is_empty());
    let held = Element {
        name: local.to_string(),
        namespace: namespace
            .and_then(Namespace::from_uri)
            .unwrap_or(Namespace::MathMl),
        attrs,
    };
    let extra = XmlNode::Element {
        prefix: prefix.map(Rc::from),
        namespace: namespace.map(Rc::from),
    };
    (held, extra)
}

fn line_of(source: &str, at: usize) -> usize {
    source[..at].matches('\n').count() + 1
}

fn normalized(source: &str) -> String {
    let source = source.strip_prefix('\u{feff}').unwrap_or(source);
    source.replace("\r\n", "\n").replace('\r', "\n")
}

impl<'a> Parser<'a> {
    fn new(document: &'a mut Document, source: &'a str, root: NodeId, scope: Scope) -> Self {
        Self {
            document,
            source,
            root,
            nodes: Vec::new(),
            facts: XmlDocument::default(),
            open: Vec::new(),
            scope,
            pending: String::new(),
            entities: HashMap::default(),
            defaults: HashMap::default(),
            active: Vec::new(),
            expanded: 0,
        }
    }

    fn append(&mut self, node: NodeId) {
        let parent = self.open.last().map_or(self.root, |open| open.node);
        self.document
            .append_child(parent, node)
            .expect("a new node goes under an open one");
    }

    fn append_marked(&mut self, node: NodeId, extra: XmlNode) {
        self.append(node);
        self.nodes.push((node, extra));
    }

    fn flush(&mut self) {
        if !self.pending.is_empty() {
            let text = std::mem::take(&mut self.pending);
            let node = self.document.create_text(text);
            self.append(node);
        }
    }

    fn whole(&mut self, reader: &mut Reader) -> Result<(), Fault> {
        if reader.text.is_empty() {
            return reader.fault("Document is empty\n");
        }
        if reader.rest().starts_with("<?xml") && reader.rest()[5..].starts_with(is_space) {
            self.declaration(reader)?;
        }
        let mut doctype = false;
        loop {
            reader.skip_space();
            if self.misc(reader)? {
                continue;
            }
            if !doctype && reader.eat("<!DOCTYPE") {
                doctype = true;
                self.doctype(reader)?;
                continue;
            }
            break;
        }
        if !reader.rest().starts_with('<') {
            return reader.fault("Start tag expected, '<' not found");
        }
        self.start_tag(reader)?;
        self.content(reader, 0, true)?;
        loop {
            reader.skip_space();
            if !self.misc(reader)? {
                break;
            }
        }
        if reader.rest().is_empty() {
            Ok(())
        } else {
            reader.fault("Extra content at the end of the document\n")
        }
    }

    fn declaration(&mut self, reader: &mut Reader) -> Result<(), Fault> {
        reader.at += 5;
        let field = |reader: &mut Reader, name: &str| -> Result<Option<String>, Fault> {
            let start = reader.at;
            if !reader.skip_space() || !reader.eat(name) {
                reader.at = start;
                return Ok(None);
            }
            reader.skip_space();
            if !reader.eat("=") {
                return reader.fault("expected '='\n");
            }
            reader.skip_space();
            match reader.quoted() {
                Some(value) => Ok(Some(value.to_string())),
                None => reader.fault("String not started expecting ' or \"\n"),
            }
        };
        self.facts.version = field(reader, "version")?;
        if self.facts.version.is_none() {
            return reader.fault("Malformed declaration expecting version\n");
        }
        self.facts.encoding = field(reader, "encoding")?;
        self.facts.standalone = match field(reader, "standalone")?.as_deref() {
            Some("yes") => Some(true),
            Some("no") => Some(false),
            Some(_) => return reader.fault("standalone accepts only 'yes' or 'no'\n"),
            None => None,
        };
        reader.skip_space();
        if reader.eat("?>") {
            Ok(())
        } else {
            reader.fault("parsing XML declaration: '?>' expected\n")
        }
    }

    // a comment or an instruction, which may stand anywhere
    fn misc(&mut self, reader: &mut Reader) -> Result<bool, Fault> {
        if reader.rest().starts_with("<!--") {
            self.flush();
            let text = Self::comment(reader)?;
            let node = self.document.create_comment(text);
            self.append(node);
            Ok(true)
        } else if reader.rest().starts_with("<?") {
            self.flush();
            let (target, data) = Self::instruction(reader)?;
            let node = self.document.create_comment(data);
            self.append_marked(node, XmlNode::Instruction(target.to_string()));
            Ok(true)
        } else {
            Ok(false)
        }
    }

    fn comment<'t>(reader: &mut Reader<'t>) -> Result<&'t str, Fault> {
        reader.at += 4;
        let rest = reader.rest();
        let Some(end) = rest.find("--") else {
            reader.at = reader.text.len();
            let shown: String = rest.chars().take(50).collect();
            return reader.fault(format!("Comment not terminated \n<!--{shown}\n"));
        };
        reader.at += end;
        if !rest[end..].starts_with("-->") {
            let shown: String = rest[..end].chars().take(50).collect();
            return reader.fault(format!("Double hyphen within comment: <!--{shown}\n"));
        }
        if let Some(bad) = rest[..end].chars().find(|&ch| !is_xml_char(ch)) {
            return reader.fault(format!(
                "xmlParseComment: invalid xmlChar value {}\n",
                bad as u32
            ));
        }
        reader.at += 3;
        Ok(&rest[..end])
    }

    fn instruction<'t>(reader: &mut Reader<'t>) -> Result<(&'t str, &'t str), Fault> {
        reader.at += 2;
        let Some(target) = reader.name() else {
            return reader.fault("xmlParsePI : no target name\n");
        };
        if target == "xml" {
            return reader.fault("XML declaration allowed only at the start of the document\n");
        }
        if target.eq_ignore_ascii_case("xml") {
            return reader.fault("xmlParsePITarget: invalid name prefix 'xml'\n");
        }
        if !reader.skip_space() && !reader.rest().starts_with("?>") {
            return reader.fault(format!("ParsePI: PI {target} space expected\n"));
        }
        let rest = reader.rest();
        let Some(end) = rest.find("?>") else {
            reader.at = reader.text.len();
            return reader.fault(format!("ParsePI: PI {target} never end ...\n"));
        };
        reader.at += end + 2;
        Ok((target, &rest[..end]))
    }

    fn doctype(&mut self, reader: &mut Reader) -> Result<(), Fault> {
        reader.skip_space();
        let Some(name) = reader.name() else {
            return reader.fault("xmlParseDocTypeDecl : no DOCTYPE name !\n");
        };
        reader.skip_space();
        let (public, system) = Self::external_id(reader)?.unwrap_or_default();
        let doctype = self.document.create_doctype(Doctype {
            name: name.to_string(),
            public,
            system,
        });
        self.append(doctype);
        reader.skip_space();
        if reader.eat("[") {
            self.subset(reader)?;
            reader.skip_space();
        }
        if reader.eat(">") {
            Ok(())
        } else {
            reader.fault("DOCTYPE improperly terminated\n")
        }
    }

    fn external_id(reader: &mut Reader) -> Result<Option<(String, String)>, Fault> {
        let public = if reader.eat("PUBLIC") {
            reader.skip_space();
            match reader.quoted() {
                Some(id) => id.to_string(),
                None => return reader.fault("PublicID \" or ' expected\n"),
            }
        } else if reader.eat("SYSTEM") {
            String::new()
        } else {
            return Ok(None);
        };
        reader.skip_space();
        match reader.quoted() {
            Some(system) => Ok(Some((public, system.to_string()))),
            None => reader.fault("SystemLiteral \" or ' expected\n"),
        }
    }

    fn subset(&mut self, reader: &mut Reader) -> Result<(), Fault> {
        loop {
            reader.skip_space();
            if reader.eat("]") {
                return Ok(());
            }
            if reader.rest().starts_with("<!--") {
                Self::comment(reader)?;
            } else if reader.rest().starts_with("<?") {
                Self::instruction(reader)?;
            } else if reader.eat("<!ENTITY") {
                self.entity_declaration(reader)?;
            } else if reader.eat("<!ATTLIST") {
                self.attribute_declaration(reader)?;
            } else if reader.eat("<!ELEMENT") || reader.eat("<!NOTATION") {
                Self::end_declaration(reader)?;
            } else if reader.eat("%") {
                reader.name();
                reader.eat(";");
            } else {
                return reader
                    .fault("xmlParseInternalSubset: error detected in Markup declaration\n");
            }
        }
    }

    fn end_declaration(reader: &mut Reader) -> Result<(), Fault> {
        loop {
            match reader.peek() {
                Some('>') => {
                    reader.at += 1;
                    return Ok(());
                }
                Some('"' | '\'') if reader.quoted().is_some() => {}
                Some(ch) if !matches!(ch, '"' | '\'') => reader.at += ch.len_utf8(),
                _ => return reader.fault("declaration doesn't end\n"),
            }
        }
    }

    fn entity_declaration(&mut self, reader: &mut Reader) -> Result<(), Fault> {
        reader.skip_space();
        let parameter = reader.eat("%");
        reader.skip_space();
        let Some(name) = reader.name() else {
            return reader.fault("xmlParseEntityDecl: no name\n");
        };
        reader.skip_space();
        // nothing outside the document is fetched, so an external entity stands for nothing
        let value = if Self::external_id(reader)?.is_some() {
            String::new()
        } else {
            let Some(literal) = reader.quoted() else {
                return reader.fault("EntityValue: \" or ' expected\n");
            };
            let mut inner = Reader {
                text: literal,
                at: 0,
                outer: Some(reader.position()),
            };
            let mut value = String::new();
            loop {
                value.push_str(inner.take_while(|ch| ch != '&'));
                if inner.rest().starts_with("&#") {
                    value.push(Self::character_reference(&mut inner)?);
                } else if inner.eat("&") {
                    value.push('&');
                } else {
                    break value;
                }
            }
        };
        if !parameter {
            self.entities
                .entry(name.to_string())
                .or_insert_with(|| value.into());
        }
        Self::end_declaration(reader)
    }

    fn attribute_declaration(&mut self, reader: &mut Reader) -> Result<(), Fault> {
        reader.skip_space();
        let Some(element) = reader.name() else {
            return reader.fault("xmlParseAttributeListDecl: no name for Element\n");
        };
        loop {
            reader.skip_space();
            if reader.eat(">") {
                return Ok(());
            }
            let Some(name) = reader.name() else {
                return reader.fault("xmlParseAttributeListDecl: no name for Attribute\n");
            };
            reader.skip_space();
            if reader.eat("NOTATION") {
                reader.skip_space();
            }
            if reader.eat("(") {
                reader.take_while(|ch| ch != ')');
                reader.eat(")");
            } else if reader.name().is_none() {
                return reader.fault("xmlParseAttributeListDecl: no type for Attribute\n");
            }
            reader.skip_space();
            if reader.eat("#REQUIRED") || reader.eat("#IMPLIED") {
                continue;
            }
            reader.eat("#FIXED");
            reader.skip_space();
            let value = self.attribute_value(reader)?;
            let known = self.defaults.entry(element.to_string()).or_default();
            if !known.iter().any(|(existing, _)| existing == name) {
                known.push((name.to_string(), value));
            }
        }
    }

    fn character_reference(reader: &mut Reader) -> Result<char, Fault> {
        reader.at += 2;
        let hexadecimal = reader.eat("x");
        let (radix, kind) = if hexadecimal {
            (16, "hexadecimal")
        } else {
            (10, "decimal")
        };
        let digits = reader.take_while(|ch| ch.is_digit(radix));
        if digits.is_empty() || !reader.eat(";") {
            return reader.fault(format!("xmlParseCharRef: invalid {kind} value\n"));
        }
        let code = u32::from_str_radix(digits, radix).unwrap_or(0x11_0000);
        match char::from_u32(code).filter(|&ch| is_xml_char(ch)) {
            Some(ch) => Ok(ch),
            None => reader.fault(format!("xmlParseCharRef: invalid xmlChar value {code}\n")),
        }
    }

    // the character a predefined entity or character reference stands for, or a declared
    // entity's replacement text
    fn reference(&mut self, reader: &mut Reader) -> Result<Result<char, Rc<str>>, Fault> {
        if reader.rest().starts_with("&#") {
            return Self::character_reference(reader).map(Ok);
        }
        reader.at += 1;
        let Some(name) = reader.name() else {
            return reader.fault("xmlParseEntityRef: no name\n");
        };
        if !reader.eat(";") {
            return reader.fault("EntityRef: expecting ';'\n");
        }
        let known = match name {
            "amp" => '&',
            "lt" => '<',
            "gt" => '>',
            "quot" => '"',
            "apos" => '\'',
            _ => {
                let Some(text) = self.entities.get(name).cloned() else {
                    return reader.fault(format!("Entity '{name}' not defined\n"));
                };
                if self.active.iter().any(|active| active == name) {
                    return reader.fault("Detected an entity reference loop\n");
                }
                self.expanded += text.len();
                if self.expanded > EXPANSION_LIMIT {
                    return reader.fault("Maximum entity amplification factor exceeded\n");
                }
                self.active.push(name.to_string());
                return Ok(Err(text));
            }
        };
        Ok(Ok(known))
    }

    fn attribute_value(&mut self, reader: &mut Reader) -> Result<String, Fault> {
        let Some(quote) = reader.peek().filter(|ch| matches!(ch, '"' | '\'')) else {
            return reader.fault("AttValue: \" or ' expected\n");
        };
        reader.at += 1;
        let mut value = String::new();
        self.attribute_text(reader, Some(quote), &mut value)?;
        if reader.peek() != Some(quote) {
            return reader.fault("AttValue: ' expected\n");
        }
        reader.at += 1;
        Ok(value)
    }

    fn attribute_text(
        &mut self,
        reader: &mut Reader,
        quote: Option<char>,
        value: &mut String,
    ) -> Result<(), Fault> {
        while let Some(ch) = reader.peek().filter(|&ch| Some(ch) != quote) {
            match ch {
                '<' => return reader.fault("Unescaped '<' not allowed in attributes values\n"),
                '&' => match self.reference(reader)? {
                    Ok(ch) => value.push(ch),
                    Err(text) => {
                        let mut inner = Reader {
                            text: &text,
                            at: 0,
                            outer: Some(reader.position()),
                        };
                        self.attribute_text(&mut inner, None, value)?;
                        self.active.pop();
                    }
                },
                _ if !is_xml_char(ch) => {
                    return reader.fault("invalid character in attribute value\n");
                }
                _ => {
                    value.push(if is_space(ch) { ' ' } else { ch });
                    reader.at += ch.len_utf8();
                }
            }
        }
        Ok(())
    }

    fn start_tag(&mut self, reader: &mut Reader) -> Result<(), Fault> {
        let at = reader.position();
        reader.at += 1;
        let Some(name) = reader.name() else {
            return reader.fault("StartTag: invalid element name\n");
        };
        let mut attributes: Vec<(String, String)> = Vec::new();
        reader.skip_space();
        while !reader.rest().is_empty()
            && !reader.rest().starts_with('>')
            && !reader.rest().starts_with("/>")
        {
            let Some(key) = reader.name() else {
                return reader.fault("error parsing attribute name\n");
            };
            reader.skip_space();
            if !reader.eat("=") {
                return reader.fault(format!(
                    "Specification mandates value for attribute {key}\n"
                ));
            }
            reader.skip_space();
            let value = self.attribute_value(reader)?;
            if attributes.iter().any(|(known, _)| known == key) {
                return reader.fault(format!("Attribute {key} redefined\n"));
            }
            attributes.push((key.to_string(), value));
            if !reader.skip_space() && !reader.rest().starts_with(['>', '/']) {
                return reader.fault("attributes construct error\n");
            }
        }
        if reader.rest().is_empty() {
            return reader.fault(format!(
                "Couldn't find end of Start Tag {name} line {}\n",
                line_of(self.source, at)
            ));
        }
        for (key, value) in self.defaults.get(name).into_iter().flatten() {
            if !attributes.iter().any(|(known, _)| known == key) {
                attributes.push((key.clone(), value.clone()));
            }
        }
        if self.open.len() >= DEPTH_LIMIT {
            return reader.fault("Excessive node nesting.\n");
        }

        let scope = self.scope.len();
        for (key, value) in &attributes {
            let prefix = match key.split_once(':') {
                Some(("xmlns", prefix)) => Some(prefix.to_string()),
                None if key == "xmlns" => None,
                _ => continue,
            };
            if prefix.is_some() && value.is_empty() {
                let prefix = prefix.unwrap_or_default();
                return reader.fault(format!(
                    "xmlns:{prefix}: Empty XML namespace is not allowed\n"
                ));
            }
            self.scope.push((prefix, value.clone()));
        }
        let mut undeclared = None;
        let (prefix, local) = split_name(name);
        let namespace = in_scope(&self.scope, prefix);
        let (prefix, local) = if prefix.is_some() && namespace.is_none() {
            undeclared = Some(format!(
                "Namespace prefix {} on {local} is not defined\n",
                prefix.unwrap_or_default()
            ));
            (None, name)
        } else {
            (prefix, local)
        };
        let mut resolved: Vec<(&str, &str)> = Vec::new();
        for (key, _) in &attributes {
            let (Some(space), tail) = split_name(key) else {
                continue;
            };
            if space == "xmlns" {
                continue;
            }
            match in_scope(&self.scope, Some(space)) {
                Some(uri) if resolved.contains(&(uri, tail)) => {
                    return reader.fault(format!(
                        "Namespaced Attribute {tail} in '{uri}' redefined\n"
                    ));
                }
                Some(uri) => resolved.push((uri, tail)),
                None => {
                    undeclared.get_or_insert_with(|| {
                        format!("Namespace prefix {space} for {tail} on {local} is not defined\n")
                    });
                }
            }
        }
        let mut attrs = Attributes::new();
        for (key, value) in &attributes {
            attrs.insert(key.clone(), value.clone());
        }
        let (held, extra) = element(namespace, prefix, local, attrs);
        let node = self.document.adopt_element(held);
        self.append_marked(node, extra);
        if let Some(message) = undeclared {
            return reader.fault(message);
        }
        if reader.eat("/>") {
            self.scope.truncate(scope);
            // an empty root still opens and closes, so the caller sees nothing left open
            return Ok(());
        }
        reader.at += 1;
        self.open.push(Open {
            node,
            name: name.to_string(),
            at,
            scope,
        });
        Ok(())
    }

    fn end_tag(&mut self, reader: &mut Reader, base: usize) -> Result<(), Fault> {
        if self.open.len() <= base {
            return reader.fault("Extra content at the end of the document\n");
        }
        reader.at += 2;
        let name = reader.name().unwrap_or_default();
        reader.skip_space();
        if !reader.eat(">") {
            return reader.fault("expected '>'\n");
        }
        let open = &self.open[self.open.len() - 1];
        if open.name != name {
            return reader.fault(format!(
                "Opening and ending tag mismatch: {} line {} and {name}\n",
                open.name,
                line_of(self.source, open.at)
            ));
        }
        self.flush();
        if let Some(open) = self.open.pop() {
            self.scope.truncate(open.scope);
        }
        Ok(())
    }

    // reads until the text ends, or with `closing` until the elements opened above `base` close
    fn content(&mut self, reader: &mut Reader, base: usize, closing: bool) -> Result<(), Fault> {
        loop {
            if closing && self.open.len() == base {
                return Ok(());
            }
            let rest = reader.rest();
            let Some(next) = rest.chars().next() else {
                let Some(open) = self.open.last().filter(|_| self.open.len() > base) else {
                    return Ok(());
                };
                let (name, line) = (open.name.clone(), line_of(self.source, open.at));
                self.flush();
                return reader.fault(format!("Premature end of data in tag {name} line {line}\n"));
            };
            if rest.starts_with("</") {
                self.end_tag(reader, base)?;
            } else if rest.starts_with("<![CDATA[") {
                self.flush();
                reader.at += 9;
                let data = reader.rest();
                let Some(end) = data.find("]]>") else {
                    reader.at = reader.text.len();
                    let length = data.chars().count().saturating_sub(2).min(50);
                    let shown: String = data.chars().take(length).collect();
                    return reader.fault(format!("CData section not finished\n{shown}\n"));
                };
                reader.at += end + 3;
                let node = self.document.create_text(&data[..end]);
                self.append_marked(node, XmlNode::Cdata);
            } else if next == '<' {
                if !self.misc(reader)? {
                    self.flush();
                    self.start_tag(reader)?;
                }
            } else if next == '&' {
                match self.reference(reader)? {
                    Ok(ch) => self.pending.push(ch),
                    Err(text) => {
                        let mut inner = Reader {
                            text: &text,
                            at: 0,
                            outer: Some(reader.position()),
                        };
                        self.content(&mut inner, self.open.len(), false)?;
                        self.active.pop();
                    }
                }
            } else {
                let run = reader.take_while(|ch| !matches!(ch, '<' | '&' | ']') && is_xml_char(ch));
                self.pending.push_str(run);
                match reader.peek() {
                    Some(']') if reader.rest().starts_with("]]>") => {
                        return reader.fault("Sequence ']]>' not allowed in content\n");
                    }
                    Some(']') => {
                        self.pending.push(']');
                        reader.at += 1;
                    }
                    Some(bad) if !is_xml_char(bad) => {
                        return reader.fault(format!("PCDATA invalid Char value {}\n", bad as u32));
                    }
                    _ => {}
                }
            }
        }
    }

    fn html(&mut self, name: &str, style: &str) -> NodeId {
        let mut attrs = Attributes::new();
        if !style.is_empty() {
            attrs.insert("style".to_string(), style.to_string());
        }
        let (held, extra) = element(Some(XHTML), None, name, attrs);
        let node = self.document.adopt_element(held);
        self.nodes.push((node, extra));
        node
    }

    // what a document that stops at an error shows: the message above what came before it
    fn report(&mut self, fault: &Fault) {
        let line = line_of(self.source, fault.at);
        let start = self.source[..fault.at].rfind('\n').map_or(0, |at| at + 1);
        let column = self.source[start..fault.at].chars().count() + 1;
        let report = self.html(
            "parsererror",
            "display: block; white-space: pre; border: 2px solid #c77; padding: 0 1em 0 1em; margin: 1em; background-color: #fdd; color: black",
        );
        let heading = self.html("h3", "");
        let message = self.html("div", "font-family:monospace;font-size:12px");
        let below = self.html("h3", "");
        for (node, text) in [
            (
                heading,
                "This page contains the following errors:".to_string(),
            ),
            (
                message,
                format!("error on line {line} at column {column}: {}", fault.message),
            ),
            (
                below,
                "Below is a rendering of the page up to the first error.".to_string(),
            ),
        ] {
            let text = self.document.create_text(text);
            self.place(node, text);
            self.place(report, node);
        }
        self.open.clear();
        let children = self.document.children(self.root).to_vec();
        let root = children
            .into_iter()
            .find(|&child| self.document.element(child).is_some());
        let svg = root.is_some_and(|root| {
            self.document
                .element(root)
                .is_some_and(|element| element.namespace == Namespace::Svg)
        });
        let above = match root {
            Some(root) if !svg => root,
            _ => {
                let html = self.html("html", "");
                let body = self.html("body", "");
                if root.is_some() {
                    let head = self.html("head", "");
                    let style = self.html("style", "");
                    let rules = self.document.create_text(
                        "html, body { height: 100% } parsererror + svg { width: 100%; height: 100% }",
                    );
                    self.place(style, rules);
                    self.place(head, style);
                    self.place(html, head);
                }
                self.place(html, body);
                if let Some(root) = root {
                    self.document.remove(root);
                    self.place(body, root);
                }
                self.place(self.root, html);
                body
            }
        };
        let first = self.document.children(above).first().copied();
        self.document
            .insert_before(above, report, first)
            .expect("the report is new");
    }

    fn place(&mut self, parent: NodeId, node: NodeId) {
        self.document
            .append_child(parent, node)
            .expect("the nodes of a report are new");
    }
}

pub(super) fn parse(document: &mut Document, source: &str, mime: &str) -> Option<Parsed> {
    let source = normalized(source);
    let root = document.create_document();
    let mut parser = Parser::new(document, &source, root, Vec::new());
    let mut reader = Reader {
        text: &source,
        at: 0,
        outer: None,
    };
    let outcome = parser.whole(&mut reader);
    if let Err(fault) = &outcome {
        parser.report(fault);
    }
    parser.facts.mime = mime.to_string();
    Some(Parsed {
        root,
        nodes: parser.nodes,
        facts: parser.facts,
        malformed: outcome.is_err(),
    })
}

// the nodes well-formed markup makes where `scope` names the namespaces, None when it is not
fn parse_fragment(
    document: &mut Document,
    source: &str,
    scope: Scope,
) -> Option<(NodeId, Vec<(NodeId, XmlNode)>)> {
    let source = normalized(source);
    let root = document.create_fragment();
    let mut parser = Parser::new(document, &source, root, scope);
    let mut reader = Reader {
        text: &source,
        at: 0,
        outer: None,
    };
    parser.content(&mut reader, 0, false).ok()?;
    parser.flush();
    Some((root, parser.nodes))
}

fn escape(output: &mut String, text: &str, attribute: bool) {
    for ch in text.chars() {
        match ch {
            '&' => output.push_str("&amp;"),
            '<' => output.push_str("&lt;"),
            '>' => output.push_str("&gt;"),
            '"' if attribute => output.push_str("&quot;"),
            '\t' if attribute => output.push_str("&#9;"),
            '\n' if attribute => output.push_str("&#10;"),
            '\r' => output.push_str("&#13;"),
            _ => output.push(ch),
        }
    }
}

// the SVG attributes with capitals, from the HTML parser's adjustment table
const SVG_ATTRIBUTES: &str = "\
    attributeName attributeType baseFrequency baseProfile calcMode clipPathUnits \
    diffuseConstant edgeMode filterUnits glyphRef gradientTransform gradientUnits kernelMatrix \
    kernelUnitLength keyPoints keySplines keyTimes lengthAdjust limitingConeAngle markerHeight \
    markerUnits markerWidth maskContentUnits maskUnits numOctaves pathLength patternContentUnits \
    patternTransform patternUnits pointsAtX pointsAtY pointsAtZ preserveAlpha \
    preserveAspectRatio primitiveUnits refX refY repeatCount repeatDur requiredExtensions \
    requiredFeatures specularConstant specularExponent spreadMethod startOffset stdDeviation \
    stitchTiles surfaceScale systemLanguage tableValues targetX targetY textLength viewBox \
    viewTarget xChannelSelector yChannelSelector zoomAndPan";

// the nodes of the store read together with what the runtime keeps about the XML ones
#[derive(Clone, Copy)]
pub(super) struct XmlView<'a> {
    pub(super) document: &'a Document,
    pub(super) nodes: &'a XmlNodes,
    pub(super) documents: &'a XmlDocuments,
}

impl<'a> XmlView<'a> {
    pub(super) fn namespace(&self, node: NodeId) -> Option<&'a str> {
        match self.nodes.get(&node) {
            Some(XmlNode::Element { namespace, .. }) => namespace.as_deref(),
            _ => Some(self.document.element(node)?.namespace.uri()),
        }
    }

    pub(super) fn prefix(&self, node: NodeId) -> Option<&'a str> {
        match self.nodes.get(&node) {
            Some(XmlNode::Element { prefix, .. }) => prefix.as_deref(),
            _ => None,
        }
    }

    // the namespace a prefix, or no prefix, stands for at an element
    pub(super) fn lookup(&self, node: NodeId, prefix: Option<&str>) -> Option<&'a str> {
        match prefix {
            Some("xml") => return Some(XML),
            Some("xmlns") => return Some(XMLNS),
            _ => {}
        }
        let declared = prefix.map_or("xmlns".to_string(), |prefix| format!("xmlns:{prefix}"));
        let mut current = Some(node);
        while let Some(node) = current {
            if self.document.element(node).is_some() {
                if self.prefix(node) == prefix
                    && let Some(uri) = self.namespace(node)
                {
                    return Some(uri);
                }
                if let Some(uri) = self.document.attribute(node, &declared) {
                    return Some(uri).filter(|uri| !uri.is_empty());
                }
            }
            current = self.document.parent(node);
        }
        None
    }

    pub(super) fn attribute_namespace(&self, node: NodeId, name: &str) -> Option<&'a str> {
        let element = self.document.element(node)?;
        let known = matches!(self.nodes.get(&node), Some(XmlNode::Element { .. }));
        if element.namespace == Namespace::Html && !known {
            return None;
        }
        match split_name(name) {
            (None, "xmlns") | (Some("xmlns"), _) => Some(XMLNS),
            (None, _) => None,
            (Some("xml"), _) => Some(XML),
            (Some(prefix), _) => known
                .then(|| self.lookup(node, Some(prefix)))
                .flatten()
                .or((prefix == "xlink").then_some(XLINK)),
        }
    }

    // the prefixes in force at an element, outermost first
    fn scope(&self, node: NodeId) -> Scope {
        let mut lines = Vec::new();
        let mut current = Some(node);
        while let Some(node) = current {
            if let Some(element) = self.document.element(node) {
                lines.push((node, element));
            }
            current = self.document.parent(node);
        }
        let mut scope = Vec::new();
        for (node, element) in lines.into_iter().rev() {
            for (key, value) in element.attrs.iter() {
                if key == "xmlns" {
                    scope.push((None, value.clone()));
                } else if let Some(prefix) = key.strip_prefix("xmlns:") {
                    scope.push((Some(prefix.to_string()), value.clone()));
                }
            }
            scope.push((
                self.prefix(node).map(str::to_string),
                self.namespace(node).unwrap_or_default().to_string(),
            ));
        }
        scope
    }

    pub(super) fn is_xml(&self, node: NodeId) -> bool {
        if self.nodes.is_empty() && self.documents.is_empty() {
            return false;
        }
        let top = self.top(node);
        match self.document.kind(top) {
            Some(NodeKind::Document) => self.documents.contains_key(&top),
            _ => {
                let marked = |node| self.nodes.contains_key(&node);
                marked(node) || marked(top)
            }
        }
    }

    fn top(&self, node: NodeId) -> NodeId {
        let mut top = node;
        while let Some(parent) = self.document.parent(top) {
            top = parent;
        }
        top
    }

    // the name of an XML element as tagName gives it; None leaves it to the HTML rules
    pub(super) fn tag_name(&self, node: NodeId) -> Option<String> {
        let XmlNode::Element { prefix, namespace } = self.nodes.get(&node)? else {
            return None;
        };
        let local = &self.document.element(node)?.name;
        let name = match prefix {
            Some(prefix) => format!("{prefix}:{local}"),
            None => local.clone(),
        };
        let top = self.top(node);
        let in_html = matches!(self.document.kind(top), Some(NodeKind::Document))
            && !self.documents.contains_key(&top);
        Some(if in_html && namespace.as_deref() == Some(XHTML) {
            name.to_ascii_uppercase()
        } else {
            name
        })
    }

    pub(super) fn matches_name(&self, node: NodeId, name: &str) -> bool {
        let Some(element) = self.document.element(node) else {
            return false;
        };
        match self.prefix(node) {
            Some(prefix) => split_name(name) == (Some(prefix), element.name.as_str()),
            None => element.name == name,
        }
    }

    pub(super) fn serialize(&self, node: NodeId) -> String {
        let mut output = String::new();
        self.write(node, &mut output);
        output
    }

    pub(super) fn serialize_children(&self, node: NodeId) -> String {
        let mut output = String::new();
        for &child in self.document.children(node) {
            self.write(child, &mut output);
        }
        output
    }

    fn write(&self, node: NodeId, output: &mut String) {
        enum Step {
            Open(NodeId),
            Close(String, usize),
        }
        let mut scope: Scope = vec![(None, String::new())];
        let mut steps = vec![Step::Open(node)];
        while let Some(step) = steps.pop() {
            let node = match step {
                Step::Open(node) => node,
                Step::Close(name, held) => {
                    output.push_str("</");
                    output.push_str(&name);
                    output.push('>');
                    scope.truncate(held);
                    continue;
                }
            };
            let children = self.document.children(node).iter().rev();
            match self.document.kind(node) {
                Some(NodeKind::Text(text)) if self.nodes.get(&node) == Some(&XmlNode::Cdata) => {
                    output.push_str("<![CDATA[");
                    output.push_str(text);
                    output.push_str("]]>");
                }
                Some(NodeKind::Text(text)) => escape(output, text, false),
                Some(NodeKind::Comment(text)) => match self.nodes.get(&node) {
                    Some(XmlNode::Instruction(target)) => {
                        output.push_str(&format!("<?{target} {text}?>"));
                    }
                    _ => output.push_str(&format!("<!--{text}-->")),
                },
                Some(NodeKind::Doctype(doctype)) => output.push_str(&doctype.markup()),
                Some(NodeKind::Document) => {
                    if let Some(facts) = self.documents.get(&node) {
                        write_prolog(facts, output);
                    }
                    steps.extend(children.map(|&child| Step::Open(child)));
                }
                Some(NodeKind::Fragment) => {
                    steps.extend(children.map(|&child| Step::Open(child)));
                }
                Some(NodeKind::Element(element)) => {
                    let held = scope.len();
                    let name = self.write_start(node, element, &mut scope, output);
                    let content = self.document.template_content(node);
                    let html = self.namespace(node) == Some(XHTML);
                    let empty = self.document.children(node).is_empty()
                        && content.is_none_or(|content| self.document.children(content).is_empty());
                    if empty && (!html || crate::dom::is_void_element(&element.name)) {
                        output.push_str(if html { " />" } else { "/>" });
                        scope.truncate(held);
                        continue;
                    }
                    output.push('>');
                    steps.push(Step::Close(name, held));
                    steps.extend(children.map(|&child| Step::Open(child)));
                    steps.extend(content.map(Step::Open));
                }
                None => {}
            }
        }
    }

    // the nodes under one as markup that shows their source, each on lines of its own
    fn write_tree(&self, root: NodeId, output: &mut String) {
        enum Step {
            Open(NodeId),
            Close(String),
        }
        let mut steps = vec![Step::Open(root)];
        while let Some(step) = steps.pop() {
            let node = match step {
                Step::Open(node) => node,
                Step::Close(name) => {
                    output.push_str("</div>");
                    escape(output, &format!("</{name}>"), false);
                    output.push_str("</details>");
                    continue;
                }
            };
            let children = self.document.children(node);
            let line = match self.document.kind(node) {
                Some(NodeKind::Document) => {
                    steps.extend(children.iter().rev().map(|&child| Step::Open(child)));
                    continue;
                }
                Some(NodeKind::Element(element)) => {
                    let name = match self.prefix(node) {
                        Some(prefix) => format!("{prefix}:{}", element.name),
                        None => element.name.clone(),
                    };
                    let mut start = format!("<{name}");
                    for (key, value) in element.attrs.iter() {
                        start.push_str(&format!(" {key}=\""));
                        escape(&mut start, value, true);
                        start.push('"');
                    }
                    if children.iter().any(|&child| !self.document.is_text(child)) {
                        output.push_str("<details open><summary>");
                        escape(output, &format!("{start}>"), false);
                        output.push_str("</summary><div>");
                        steps.push(Step::Close(name));
                        steps.extend(children.iter().rev().map(|&child| Step::Open(child)));
                        continue;
                    }
                    match children.is_empty() {
                        true => format!("{start}/>"),
                        false => format!("{start}>{}</{name}>", self.serialize_children(node)),
                    }
                }
                Some(NodeKind::Text(text)) if text.trim().is_empty() => continue,
                Some(_) => self.serialize(node),
                None => continue,
            };
            output.push_str("<div>");
            escape(output, &line, false);
            output.push_str("</div>");
        }
    }

    fn write_start(
        &self,
        node: NodeId,
        element: &Element,
        scope: &mut Scope,
        output: &mut String,
    ) -> String {
        let prefix = self.prefix(node);
        let namespace = self.namespace(node).unwrap_or_default();
        let name = match prefix {
            Some(prefix) => format!("{prefix}:{}", element.name),
            None => element.name.clone(),
        };
        output.push('<');
        output.push_str(&name);
        // a default namespace declaration the element itself contradicts is left out
        let stale =
            |key: &str, value: &str| prefix.is_none() && key == "xmlns" && value != namespace;
        let mut own = Vec::new();
        for (key, value) in element.attrs.iter() {
            if key == "xmlns" && !stale(key, value) {
                own.push((None, value.clone()));
            } else if let Some(prefix) = key.strip_prefix("xmlns:") {
                own.push((Some(prefix.to_string()), value.clone()));
            }
        }
        scope.extend(own);
        let declare = |scope: &mut Scope, prefix: Option<&str>, uri: &str, output: &mut String| {
            if in_scope(scope, prefix) == Some(uri) {
                return;
            }
            output.push_str(" xmlns");
            if let Some(prefix) = prefix {
                output.push(':');
                output.push_str(prefix);
            }
            output.push_str("=\"");
            escape(output, uri, true);
            output.push('"');
            scope.push((prefix.map(str::to_string), uri.to_string()));
        };
        declare(scope, prefix, namespace, output);
        for (key, value) in element.attrs.iter() {
            if stale(key, value) {
                continue;
            }
            if let (Some(space), _) = split_name(key)
                && !matches!(space, "xml" | "xmlns")
                && let Some(uri) = self.attribute_namespace(node, key)
            {
                declare(scope, Some(space), uri, output);
            }
            output.push(' ');
            // the HTML parser's store holds attribute names in lower case
            let html_svg = element.namespace == Namespace::Svg && !self.nodes.contains_key(&node);
            let written = SVG_ATTRIBUTES
                .split_ascii_whitespace()
                .find(|name| html_svg && name.eq_ignore_ascii_case(key))
                .unwrap_or(key);
            output.push_str(written);
            output.push_str("=\"");
            escape(output, value, true);
            output.push('"');
        }
        name
    }
}

// an XML document a page or a frame was sent, as the markup that shows it, and whether that is
// the document's own: XHTML and drawings are, while of any other the tree is shown
pub(crate) fn shown_xml(source: &str, mime: &str) -> (String, bool) {
    let mut document = Document::new();
    let Some(parsed) = parse(&mut document, source, mime) else {
        return (source.to_string(), true);
    };
    if parsed.malformed && mime == "application/xhtml+xml" {
        return (source.to_string(), true);
    }
    let nodes = parsed.nodes.into_iter().collect();
    let documents = HashMap::from_iter([(parsed.root, parsed.facts)]);
    let view = XmlView {
        document: &document,
        nodes: &nodes,
        documents: &documents,
    };
    let top = (document.children(parsed.root).iter())
        .find(|&&node| document.element(node).is_some())
        .and_then(|&node| view.namespace(node))
        .filter(|_| !parsed.malformed);
    if top == Some(XHTML) {
        let own = document.inner_html(parsed.root);
        return (format!("<!DOCTYPE html>{own}"), true);
    }
    if top == Some(Namespace::Svg.uri()) {
        let own = document.inner_html(parsed.root);
        let style = "<style>html, body { margin: 0; height: 100% } body > svg { display: block } \
                     body > svg:not([height]) { height: 100% }</style>";
        return (format!("<!DOCTYPE html>{style}{own}"), true);
    }
    let note = match parsed.malformed {
        true => "This XML file is malformed. What could be read of it is shown below.",
        false => {
            "This XML file does not appear to have any style information associated with it. The \
             document tree is shown below."
        }
    };
    let mut shown = format!(
        "<!DOCTYPE html><meta name=\"color-scheme\" content=\"light dark\"><style>body {{ margin: 0 \
         }} header {{ margin: 10px; padding-bottom: 5px; border-bottom: 2px solid }} main {{ \
         margin: 1em 20px; font: 13px monospace; white-space: pre-wrap; overflow-wrap: break-word \
         }} details > div {{ margin-left: 2em }}</style><header>{note}</header><main>"
    );
    view.write_tree(parsed.root, &mut shown);
    shown.push_str("</main>");
    (shown, false)
}

fn write_prolog(facts: &XmlDocument, output: &mut String) {
    if let Some(version) = &facts.version {
        output.push_str(&format!("<?xml version=\"{version}\""));
        if let Some(encoding) = &facts.encoding {
            output.push_str(&format!(" encoding=\"{encoding}\""));
        }
        if let Some(standalone) = facts.standalone {
            let word = if standalone { "yes" } else { "no" };
            output.push_str(&format!(" standalone=\"{word}\""));
        }
        output.push_str("?>");
    }
}

impl ScriptRuntime {
    pub(super) fn with_xml<T>(&self, read: impl FnOnce(XmlView<'_>) -> T) -> T {
        read(XmlView {
            document: &self.document.borrow(),
            nodes: &self.xml_nodes,
            documents: &self.xml_documents,
        })
    }

    pub(super) fn is_xml(&self, node: NodeId) -> bool {
        self.with_xml(|view| view.is_xml(node))
    }

    // the interface of a node, counting the kinds only XML documents hold
    pub(super) fn node_interface(&self, node: NodeId) -> &'static str {
        if self.xml_documents.contains_key(&node) {
            return "XMLDocument";
        }
        match self.xml_nodes.get(&node) {
            Some(XmlNode::Cdata) => "CDATASection",
            Some(XmlNode::Instruction(_)) => "ProcessingInstruction",
            Some(XmlNode::Element { namespace, .. })
                if namespace
                    .as_deref()
                    .is_none_or(|uri| Namespace::from_uri(uri).is_none()) =>
            {
                "Element"
            }
            _ => interfaces::interface_of(&self.document.borrow(), node),
        }
    }

    pub(super) fn node_type(&self, node: NodeId) -> u8 {
        match self.xml_nodes.get(&node) {
            Some(XmlNode::Cdata) => return 4,
            Some(XmlNode::Instruction(_)) => return 7,
            _ => {}
        }
        match self.document.borrow().kind(node) {
            Some(NodeKind::Text(_)) => 3,
            Some(NodeKind::Comment(_)) => 8,
            Some(NodeKind::Document) => 9,
            Some(NodeKind::Doctype(_)) => 10,
            Some(NodeKind::Fragment) => 11,
            _ => 1,
        }
    }

    // nodeName where an XML document has one of its own to give
    pub(super) fn xml_node_name(&self, node: NodeId) -> Option<String> {
        match self.xml_nodes.get(&node)? {
            XmlNode::Cdata => Some("#cdata-section".to_string()),
            XmlNode::Instruction(target) => Some(target.clone()),
            XmlNode::Element { .. } => self.with_xml(|view| view.tag_name(node)),
        }
    }

    pub(super) fn hold_xml(&mut self, parsed: Parsed, url: Option<String>) -> NodeId {
        self.xml_nodes.extend(parsed.nodes);
        let facts = XmlDocument {
            url,
            ..parsed.facts
        };
        self.xml_documents.insert(parsed.root, facts);
        parsed.root
    }

    pub(super) fn parse_xml(&mut self, source: &str, mime: &str) -> Result<Parsed, ScriptError> {
        let parsed = parse(&mut self.document.borrow_mut(), source, mime);
        parsed.ok_or_else(|| runtime_error("the document could not be made"))
    }

    // markup set on an XML element, read with the prefixes in force there
    pub(super) fn parse_xml_fragment(
        &mut self,
        context: NodeId,
        source: &str,
    ) -> Result<NodeId, ScriptError> {
        let scope = self.with_xml(|view| view.scope(context));
        let parsed = parse_fragment(&mut self.document.borrow_mut(), source, scope);
        let Some((root, nodes)) = parsed else {
            return Err(self.throw_value(dom_exception(
                "SyntaxError",
                "Failed to set the 'innerHTML' property on 'Element': The provided markup is invalid XML, and therefore cannot be inserted into an XML document.",
            )));
        };
        self.xml_nodes.extend(nodes);
        Ok(root)
    }

    pub(super) fn create_xml_element(
        &mut self,
        namespace: Option<&str>,
        prefix: Option<&str>,
        local: &str,
    ) -> NodeId {
        let (held, extra) = element(namespace, prefix, local, Attributes::new());
        let node = self.document.borrow_mut().adopt_element(held);
        self.xml_nodes.insert(node, extra);
        self.note_created(node);
        node
    }

    pub(super) fn check_qualified_name(
        &mut self,
        failed: &str,
        namespace: Option<&str>,
        name: &str,
    ) -> Result<(), ScriptError> {
        if !valid_element_local_name(name) {
            let wrong = name
                .char_indices()
                .map(|(at, ch)| (ch, &name[..at + ch.len_utf8()]))
                .find(|(_, start)| !valid_element_local_name(start));
            let reason = match wrong {
                Some((ch, _)) => {
                    format!(
                        "The qualified name provided ('{name}') contains the invalid character '{ch}'."
                    )
                }
                None => "The qualified name provided is empty.".to_string(),
            };
            return Err(self.throw_value(dom_exception(
                "InvalidCharacterError",
                &format!("{failed}: {reason}"),
            )));
        }
        self.check_name_namespace(failed, namespace, name)
    }

    // the same for an attribute, whose names may hold nearly anything
    pub(super) fn check_attribute_qualified_name(
        &mut self,
        failed: &str,
        namespace: Option<&str>,
        name: &str,
    ) -> Result<(), ScriptError> {
        if !valid_attribute_name(name) {
            return Err(self.throw_value(dom_exception(
                "InvalidCharacterError",
                &format!("{failed}: '{name}' is an invalid attribute name."),
            )));
        }
        self.check_name_namespace(failed, namespace, name)
    }

    pub(super) fn check_attribute_name(
        &mut self,
        method: &str,
        name: &str,
    ) -> Result<(), ScriptError> {
        if valid_attribute_name(name) {
            return Ok(());
        }
        Err(self.throw_value(dom_exception(
            "InvalidCharacterError",
            &format!(
                "Failed to execute '{method}' on 'Element': '{name}' is not a valid attribute name."
            ),
        )))
    }

    fn check_name_namespace(
        &mut self,
        failed: &str,
        namespace: Option<&str>,
        name: &str,
    ) -> Result<(), ScriptError> {
        if let Some((prefix, local)) = name.split_once(':')
            && (prefix.is_empty() || local.is_empty())
        {
            let part = if prefix.is_empty() {
                "namespace prefix"
            } else {
                "local name"
            };
            return Err(self.throw_value(dom_exception(
                "InvalidCharacterError",
                &format!("{failed}: The qualified name provided ('{name}') has an empty {part}."),
            )));
        }
        let prefix = split_name(name).0;
        if (prefix.is_some() && namespace.is_none())
            || (prefix == Some("xml") && namespace != Some(XML))
            || (prefix.unwrap_or(name) == "xmlns") != (namespace == Some(XMLNS))
        {
            return Err(self.throw_value(dom_exception(
                "NamespaceError",
                &format!(
                    "{failed}: The namespace URI provided ('{}') is not valid for the qualified name provided ('{name}').",
                    namespace.unwrap_or_default()
                ),
            )));
        }
        Ok(())
    }

    // whether the node store alone can hold an element made in a document
    pub(super) fn plain_element(&self, root: NodeId, namespace: Namespace, name: &str) -> bool {
        !name.contains(':')
            && !self.xml_documents.contains_key(&root)
            && (namespace != Namespace::Html || !name.bytes().any(|b| b.is_ascii_uppercase()))
    }

    pub(super) fn create_marked(&mut self, data: String, extra: XmlNode) -> Value {
        let node = {
            let mut document = self.document.borrow_mut();
            match extra {
                XmlNode::Cdata => document.create_text(data),
                _ => document.create_comment(data),
            }
        };
        self.xml_nodes.insert(node, extra);
        self.note_created(node);
        self.node_value(node)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn round(source: &str) -> (bool, String) {
        let mut document = Document::parse("<p></p>").unwrap();
        let parsed = parse(&mut document, source, "text/xml").unwrap();
        let nodes = parsed.nodes.into_iter().collect();
        let mut documents = XmlDocuments::default();
        documents.insert(parsed.root, parsed.facts);
        let view = XmlView {
            document: &document,
            nodes: &nodes,
            documents: &documents,
        };
        (parsed.malformed, view.serialize(parsed.root))
    }

    #[test]
    fn well_formed_xml_is_written_back_as_it_was_read() {
        for source in [
            r#"<?xml version="1.0" encoding="utf-8"?><!-- c --><Feed xmlns="http://a.test/f" xmlns:dc="http://dc.test/" Ver="1"><Item dc:Id="7"><dc:creator>Bob &amp; AB</dc:creator><![CDATA[<raw>&]]></Item><?go now?><Item/></Feed>"#,
            r#"<html xmlns="http://www.w3.org/1999/xhtml"><body><br /><p></p><svg xmlns="http://www.w3.org/2000/svg" viewBox="0 0 1 1"><g/></svg></body></html>"#,
            r#"<r a="1&#10;2 3"/>"#,
        ] {
            assert_eq!(round(source), (false, source.to_string()));
        }
        assert_eq!(
            round("<!DOCTYPE r [<!ENTITY me \"you\"><!ATTLIST r k CDATA 'dv'>]>\r\n<r>&me;</r>").1,
            r#"<!DOCTYPE r><r k="dv">you</r>"#
        );
        assert_eq!(round("<r a='1\n2\t3'>]</r>").1, r#"<r a="1 2 3">]</r>"#);
    }

    #[test]
    fn malformed_xml_says_where_and_why() {
        for (source, place, message) in [
            (
                "<r><b></r>",
                "1 at column 11",
                "Opening and ending tag mismatch: b line 1 and r",
            ),
            (
                "<r>\n<b>",
                "2 at column 4",
                "Premature end of data in tag b line 2",
            ),
            ("", "1 at column 1", "Document is empty"),
            (
                "hello",
                "1 at column 1",
                "Start tag expected, '&lt;' not found",
            ),
            (
                "<a/><b/>",
                "1 at column 5",
                "Extra content at the end of the document",
            ),
            ("<r a=1/>", "1 at column 6", "AttValue: \" or ' expected"),
            (
                "<r a/>",
                "1 at column 5",
                "Specification mandates value for attribute a",
            ),
            (
                "<r a=\"1\" a=\"2\"/>",
                "1 at column 15",
                "Attribute a redefined",
            ),
            (
                "<r>a & b</r>",
                "1 at column 7",
                "xmlParseEntityRef: no name",
            ),
            (
                "<r>&nbsp;</r>",
                "1 at column 10",
                "Entity 'nbsp' not defined",
            ),
            (
                "<r><z:q/></r>",
                "1 at column 8",
                "Namespace prefix z on q is not defined",
            ),
            (
                "<r a=\"<\"/>",
                "1 at column 7",
                "Unescaped '&lt;' not allowed in attributes values",
            ),
            (
                " <?xml version=\"1.0\"?><r/>",
                "1 at column 7",
                "XML declaration allowed only at the start of the document",
            ),
            (
                "<r>]]></r>",
                "1 at column 4",
                "Sequence ']]&gt;' not allowed in content",
            ),
            (
                "<r><!-- a -- b --></r>",
                "1 at column 11",
                "Double hyphen within comment: &lt;!-- a ",
            ),
            (
                "<r><1/></r>",
                "1 at column 5",
                "StartTag: invalid element name",
            ),
            ("<r><b</r>", "1 at column 6", "error parsing attribute name"),
            (
                "<r><![CDATA[a</r>",
                "1 at column 18",
                "CData section not finished\na&lt;/",
            ),
            (
                "<r a=\"1\"b=\"2\"/>",
                "1 at column 9",
                "attributes construct error",
            ),
            (
                "<r>\u{1}</r>",
                "1 at column 4",
                "PCDATA invalid Char value 1",
            ),
            (
                "<r>&#0;</r>",
                "1 at column 8",
                "xmlParseCharRef: invalid xmlChar value 0",
            ),
            ("<r>&amp</r>", "1 at column 8", "EntityRef: expecting ';'"),
        ] {
            let (malformed, text) = round(source);
            assert!(malformed, "{source}");
            let expected = format!("error on line {place}: {message}");
            assert!(text.contains(&expected), "{source}: {text}");
        }
    }

    #[test]
    fn entities_cannot_loop_or_grow_without_end() {
        let looping = "<!DOCTYPE r [<!ENTITY a '&b;'><!ENTITY b '&a;'>]><r>&a;</r>";
        assert!(round(looping).1.contains("entity reference loop"));
        let mut source = "<!DOCTYPE r [<!ENTITY e0 'aaaaaaaaaa'>".to_string();
        for level in 1..12 {
            let body = format!("&e{};", level - 1).repeat(10);
            source.push_str(&format!("<!ENTITY e{level} '{body}'>"));
        }
        source.push_str("]><r>&e11;</r>");
        assert!(round(&source).1.contains("amplification"));
    }

    fn page(script: &str) -> String {
        let document = Document::parse("<div id=h></div>").unwrap();
        let mut runtime = ScriptRuntime::new(Rc::new(RefCell::new(document)));
        runtime
            .execute(&format!("console.log((() => {{ {script} }})())"))
            .unwrap();
        runtime.logs().last().unwrap().clone()
    }

    const FEED: &str = r#"const d = new DOMParser().parseFromString('<Feed xmlns="http://a.test/f" xmlns:dc="http://dc.test/" Ver="1"><Item dc:Id="7"><dc:creator>Bob</dc:creator><![CDATA[<raw>]]></Item><?go now?><Item/></Feed>', 'text/xml');
        const item = d.documentElement.firstChild, creator = item.firstChild, go = d.documentElement.childNodes[1];"#;

    #[test]
    fn a_parsed_document_keeps_names_namespaces_and_node_types() {
        let read = |script: &str| page(&format!("{FEED} return [{script}].join('|')"));
        assert_eq!(
            read(
                "d, d instanceof HTMLDocument, d.contentType, d.body, item, item.tagName, creator.tagName, creator.localName, creator.prefix, creator.namespaceURI"
            ),
            "[object XMLDocument]|false|text/xml||[object Element]|Item|dc:creator|creator|dc|http://dc.test/"
        );
        assert_eq!(
            read(
                "item.lastChild.nodeType, item.lastChild, go.nodeType, go.target, go.data, item.textContent"
            ),
            "4|[object CDATASection]|7|go|now|Bob<raw>"
        );
        assert_eq!(
            read(
                "d.getElementsByTagName('Item').length, d.getElementsByTagName('item').length, d.getElementsByTagName('dc:creator').length, d.getElementsByTagNameNS('http://dc.test/', 'creator').length, d.querySelectorAll('Item').length, d.querySelectorAll('item').length, d.querySelectorAll('*|creator').length, d.querySelectorAll('Feed[Ver] > Item').length, d.querySelectorAll('[ver]').length, item.matches('Item'), creator.closest('Feed') === d.documentElement"
            ),
            "2|0|1|1|2|0|1|2|0|true|true"
        );
        assert_eq!(
            read(
                "item.getAttributeNS('http://dc.test/', 'Id'), creator.lookupNamespaceURI('dc'), creator.lookupNamespaceURI(null), creator.lookupPrefix('http://dc.test/'), item.isEqualNode(item.cloneNode(true)), item.cloneNode(true).firstChild.tagName"
            ),
            "7|http://dc.test/|http://a.test/f|dc|true|dc:creator"
        );
        assert_eq!(
            read(
                "d.evaluate('count(//Item)', d, null, 1, null).numberValue, d.evaluate('count(//x:Item)', d, () => 'http://a.test/f', 1, null).numberValue, d.evaluate('count(//processing-instruction())', d, null, 1, null).numberValue"
            ),
            "0|2|1"
        );
    }

    #[test]
    fn xml_documents_make_and_take_xml() {
        assert_eq!(
            page(
                r#"const d = document.implementation.createDocument('http://a/', 'p:Root', null);
                d.documentElement.append(d.createElement('Foo'), d.createElementNS('http://z/', 'z:Bar'), d.createCDATASection('a<'), d.createProcessingInstruction('t', 'd'));
                return new XMLSerializer().serializeToString(d)"#
            ),
            r#"<p:Root xmlns:p="http://a/"><Foo/><z:Bar xmlns:z="http://z/"/><![CDATA[a<]]><?t d?></p:Root>"#
        );
        let set = |markup: &str| {
            page(&format!(
                "{FEED} try {{ item.innerHTML = '{markup}'; return item.firstChild.tagName + item.innerHTML }} catch (e) {{ return e.name + item.childNodes.length }}"
            ))
        };
        assert_eq!(set("<Aa/>"), r#"Aa<Aa xmlns="http://a.test/f"/>"#);
        assert_eq!(set("<Aa>"), "SyntaxError2");
        assert_eq!(
            page(
                "return ['1', 'xml:a', 'xmlns'].map(name => { try { document.createElementNS('u', name) } catch (e) { return e.name } }).join('|')"
            ),
            "InvalidCharacterError|NamespaceError|NamespaceError"
        );
        assert_eq!(
            page("try { document.createCDATASection('a') } catch (e) { return e.name }"),
            "NotSupportedError"
        );
    }
}
