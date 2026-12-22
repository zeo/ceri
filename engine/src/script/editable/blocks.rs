// the commands that work on whole lines: lists, indents, alignment and block formats
use super::*;

const LISTS: &[&str] = &["ul", "ol"];
const INDENT_STYLE: &str = "margin: 0 0 0 40px; border: none; padding: 0px;";
const HEADINGS_AND_TEXT: &[&str] = &["p", "div", "pre", "h1", "h2", "h3", "h4", "h5", "h6"];
const BLOCK_FORMATS: &[&str] = &[
    "address",
    "article",
    "aside",
    "blockquote",
    "dd",
    "div",
    "dl",
    "dt",
    "footer",
    "h1",
    "h2",
    "h3",
    "h4",
    "h5",
    "h6",
    "header",
    "hgroup",
    "main",
    "nav",
    "p",
    "pre",
    "section",
];

// the block name formatBlock was asked for, which may come in angle brackets
pub(super) fn block_format(value: &str) -> Option<&'static str> {
    let name = value
        .strip_prefix('<')
        .and_then(|rest| rest.strip_suffix('>'))
        .unwrap_or(value)
        .to_ascii_lowercase();
    BLOCK_FORMATS.iter().find(|&&known| known == name).copied()
}

// siblings that show as one line, and the br that ends it when others follow
struct Line {
    nodes: Vec<NodeId>,
    line_break: Option<NodeId>,
}

impl Line {
    fn last(&self) -> NodeId {
        self.line_break.unwrap_or(self.nodes[self.nodes.len() - 1])
    }
}

// a place that survives the elements around it being split, moved or unwrapped
#[derive(Clone, Copy)]
enum Place {
    In(Boundary),
    Before(NodeId),
    After(NodeId),
}

impl ScriptRuntime {
    fn keep_place(&self, at: Boundary) -> Place {
        if self.is_text(at.node) {
            return Place::In(at);
        }
        if let Some(next) = self.child_at(at.node, at.offset) {
            return Place::Before(next);
        }
        at.offset
            .checked_sub(1)
            .and_then(|index| self.child_at(at.node, index))
            .map_or(Place::In(at), Place::After)
    }

    fn kept_place(&mut self, host: NodeId, place: Place) -> Boundary {
        let node = match place {
            Place::In(at) => at.node,
            Place::Before(node) | Place::After(node) => node,
        };
        if !self.document.borrow().is_inclusive_ancestor(host, node) {
            return self.first_place(host);
        }
        match place {
            Place::In(at) => at,
            Place::Before(node) => self.before(node),
            Place::After(node) => self.after(node),
        }
    }

    pub(super) fn stands_as_block(&mut self, node: NodeId) -> bool {
        self.flow(node) == Flow::Block || self.has_tag(node, &["hr"])
    }

    fn line_at(&mut self, host: NodeId, at: Boundary) -> Option<Line> {
        let block = self.block_of(host, at.node);
        let mut node = if at.node == block {
            self.child_at(block, at.offset)
                .or_else(|| self.child_at(block, at.offset.checked_sub(1)?))?
        } else {
            at.node
        };
        while self.parent_of(node) != block {
            node = self.parent_of(node);
        }
        if self.stands_as_block(node) {
            return None;
        }
        let siblings = self.document.borrow().children(block).to_vec();
        let index = siblings.iter().position(|&sibling| sibling == node)?;
        let mut start = index;
        while start > 0
            && self.flow(siblings[start - 1]) != Flow::Break
            && !self.stands_as_block(siblings[start - 1])
        {
            start -= 1;
        }
        let mut end = index;
        while end < siblings.len()
            && self.flow(siblings[end]) != Flow::Break
            && !self.stands_as_block(siblings[end])
        {
            end += 1;
        }
        let line_break = siblings
            .get(end)
            .copied()
            .filter(|&node| self.flow(node) == Flow::Break);
        let unseen = |runtime: &mut Self, node: NodeId| {
            runtime.is_text(node) && runtime.collapses(node) && is_blank(&runtime.units(node))
        };
        while start < end && unseen(self, siblings[start]) {
            start += 1;
        }
        while start < end && unseen(self, siblings[end - 1]) {
            end -= 1;
        }
        if start < end {
            return Some(Line {
                nodes: siblings[start..end].to_vec(),
                line_break,
            });
        }
        line_break.map(|node| Line {
            nodes: vec![node],
            line_break: None,
        })
    }

    fn lines(&mut self, host: NodeId, range: LiveRange) -> Vec<Line> {
        let range = self.trimmed(host, range);
        let last = self.boundary_position(range.end);
        let mut found = Vec::new();
        let mut at = range.start;
        loop {
            let from = match self.line_at(host, at) {
                Some(line) => {
                    let from = self.after(line.last());
                    found.push(line);
                    from
                }
                None => match self.neighbor(host, at, true).leaf {
                    Some((leaf, _)) if self.before(leaf) == at => self.after(leaf),
                    _ => at,
                },
            };
            let Some(leaf) = self.neighbor(host, from, true).leaf else {
                return found;
            };
            let opens = self.leaf_edge(leaf, false);
            let position = self.boundary_position(opens);
            if position > last || (position == last && leaf.1 == Flow::Text) {
                return found;
            }
            at = self.before(leaf.0);
        }
    }

    // a block that holds one run of text, which a command may change or replace as a whole
    fn is_paragraph(&mut self, host: NodeId, block: NodeId) -> bool {
        if block == host
            || !self.has_tag(block, BLOCK_FORMATS)
            || self.has_tag(block, &["blockquote", "dl"])
        {
            return false;
        }
        self.holds_only_text(block)
    }

    fn holds_only_text(&mut self, block: NodeId) -> bool {
        let children = self.document.borrow().children(block).to_vec();
        !children
            .into_iter()
            .any(|child| self.stands_as_block(child))
    }

    // splits the elements between some siblings and an ancestor so that one child of the
    // ancestor holds them and nothing else
    pub(super) fn isolate(
        &mut self,
        first: NodeId,
        last: NodeId,
        ancestor: NodeId,
    ) -> Result<NodeId, ScriptError> {
        let end = self.after(last);
        self.split_to(end, ancestor)?;
        let start = self.before(first);
        let at = self.split_to(start, ancestor)?;
        self.child_at(ancestor, at.offset)
            .ok_or_else(|| runtime_error("the edited node no longer exists"))
    }

    fn drop_bare_lists(&mut self, around: NodeId) -> Result<(), ScriptError> {
        for forward in [false, true] {
            let sibling = self.document.borrow().sibling(around, forward);
            if let Some(list) = sibling.filter(|&node| self.has_tag(node, LISTS)) {
                let document = self.document.borrow();
                let bare = document
                    .children(list)
                    .iter()
                    .all(|&child| document.is_text(child) && is_blank(&self.units(child)));
                drop(document);
                if bare {
                    self.remove_node(list)?;
                }
            }
        }
        Ok(())
    }

    // the paragraph, or the quote when those count, that holds a line and nothing else,
    // splitting one that holds more
    fn own_paragraph(
        &mut self,
        host: NodeId,
        line: &Line,
        quotes: bool,
    ) -> Result<Option<NodeId>, ScriptError> {
        let (first, last) = (line.nodes[0], line.last());
        let block = self.parent_of(first);
        if !self.is_paragraph(host, block)
            && !(quotes && self.has_tag(block, &["blockquote"]) && self.holds_only_text(block))
        {
            return Ok(None);
        }
        let parent = self.parent_of(block);
        let alone = self.isolate(first, last, parent)?;
        let previous = self.document.borrow().sibling(alone, false);
        if let Some(line_break) = line.line_break {
            self.remove_node(line_break)?;
        }
        // the br that ended the line before has nothing to divide any more
        if let Some(ended) = previous.filter(|&node| node == block) {
            let children = self.document.borrow().children(ended).to_vec();
            if let [.., text, line_break] = children[..]
                && self.flow(line_break) == Flow::Break
                && self.flow(text) != Flow::Break
            {
                self.remove_node(line_break)?;
            }
        }
        Ok(Some(alone))
    }

    fn gather(&mut self, line: &Line, into: NodeId) -> Result<(), ScriptError> {
        for &node in &line.nodes {
            self.insert_node(into, node, None)?;
        }
        if let Some(line_break) = line.line_break {
            self.remove_node(line_break)?;
        }
        Ok(())
    }

    // takes an element away from around its children, keeping them on lines of their own
    fn dissolve(&mut self, host: NodeId, node: NodeId) -> Result<(), ScriptError> {
        let children = self.document.borrow().children(node).to_vec();
        let parent = self.parent_of(node);
        let outside = self.before(node);
        let opens = match children.first() {
            Some(&first) => !self.stands_as_block(first) && !self.starts_line(host, outside),
            None => false,
        };
        let closes = match children.last() {
            Some(&last) => {
                let next = self.after(node);
                !self.stands_as_block(last)
                    && self.flow(last) != Flow::Break
                    && self.holds_later(parent, next.offset)
            }
            None => false,
        };
        if opens {
            let line_break = self.new_element("br");
            self.insert_node(parent, line_break, Some(node))?;
        }
        if closes {
            let line_break = self.new_element("br");
            let next = self.after(node);
            self.insert_at(next, line_break)?;
        }
        self.unwrap(node)
    }

    fn nearest(&self, host: NodeId, node: NodeId, tags: &[&str]) -> Option<NodeId> {
        self.tagged_ancestor(host, node, tags)
            .filter(|&found| self.enclosure(host, node) == self.enclosure(host, found))
    }

    // moves an item one level out of its lists, and out of being an item at the last
    fn lift_item(&mut self, host: NodeId, item: NodeId) -> Result<(), ScriptError> {
        let list = self.parent_of(item);
        if list == host || !self.has_tag(list, LISTS) {
            return self.dissolve(host, item);
        }
        let outer = self.parent_of(list);
        let within = if outer != host && self.has_tag(outer, LISTS) {
            Some(outer)
        } else if outer != host && self.has_tag(outer, &["li"]) {
            Some(self.parent_of(outer)).filter(|&node| node != host && self.has_tag(node, LISTS))
        } else {
            None
        };
        let alone = self.isolate(item, item, within.unwrap_or(outer))?;
        self.drop_bare_lists(alone)?;
        let at = self.before(alone);
        self.insert_at(at, item)?;
        self.remove_node(alone)?;
        if within.is_some() {
            // what is left of the outer item below holds only the rest of the inner list
            let next = self.document.borrow().sibling(item, true);
            if let Some(rest) = next.filter(|&node| self.has_tag(node, &["li"])) {
                let first = self.child_at(rest, 0);
                if first.is_some_and(|node| self.has_tag(node, LISTS)) {
                    self.unwrap(rest)?;
                }
            }
            return Ok(());
        }
        let children = self.document.borrow().children(item).to_vec();
        if let [only] = children[..]
            && self.has_tag(only, &["p", "div"])
            && self.is_paragraph(host, only)
        {
            self.unwrap(only)?;
        }
        self.dissolve(host, item)
    }

    // the list right beside one, looking through the paragraphs around either
    fn adjoining_list(&mut self, host: NodeId, list: NodeId, forward: bool) -> Option<NodeId> {
        let seen = |runtime: &mut Self, mut node: Option<NodeId>| {
            while let Some(blank) = node.filter(|&node| {
                runtime.flow(node) == Flow::Hidden
                    || (runtime.is_text(node) && is_blank(&runtime.units(node)))
            }) {
                node = runtime.document.borrow().sibling(blank, forward);
            }
            node
        };
        let mut node = list;
        let mut found = loop {
            let sibling = self.document.borrow().sibling(node, forward);
            if let Some(sibling) = seen(self, sibling) {
                break sibling;
            }
            node = self.parent_of(node);
            if node == host || !self.has_tag(node, HEADINGS_AND_TEXT) {
                return None;
            }
        };
        loop {
            if self.has_tag(found, LISTS) {
                let document = self.document.borrow();
                let name = |node| document.element(node).map(|element| &element.name);
                return (name(found) == name(list)).then_some(found);
            }
            if !self.has_tag(found, HEADINGS_AND_TEXT) {
                return None;
            }
            let nearest = {
                let document = self.document.borrow();
                let children = document.children(found);
                if forward {
                    children.first().copied()
                } else {
                    children.last().copied()
                }
            };
            found = nearest?;
        }
    }

    fn join_lists(&mut self, host: NodeId, list: NodeId) -> Result<(), ScriptError> {
        let mut list = list;
        if let Some(previous) = self.adjoining_list(host, list, false) {
            let emptied = self.parent_of(list);
            self.move_children(list, 0, previous)?;
            self.remove_node(list)?;
            self.prune(host, emptied)?;
            list = previous;
        }
        if let Some(next) = self.adjoining_list(host, list, true) {
            let emptied = self.parent_of(list);
            let first = self.child_at(next, 0);
            let items = self.document.borrow().children(list).to_vec();
            for item in items {
                self.insert_node(next, item, first)?;
            }
            self.remove_node(list)?;
            self.prune(host, emptied)?;
        }
        Ok(())
    }

    fn list_line(
        &mut self,
        host: NodeId,
        line: &Line,
        tag: &'static str,
    ) -> Result<(), ScriptError> {
        let list = self.new_element(tag);
        if let Some(item) = self.nearest(host, line.nodes[0], &["li"]) {
            let old = self.parent_of(item);
            if old == host || !self.has_tag(old, LISTS) {
                let at = self.before(item);
                self.insert_at(at, list)?;
                self.insert_node(list, item, None)?;
            } else if self.has_tag(old, &[tag]) {
                return Ok(());
            } else {
                let outer = self.parent_of(old);
                let alone = self.isolate(item, item, outer)?;
                self.drop_bare_lists(alone)?;
                let at = self.before(alone);
                self.insert_at(at, list)?;
                self.move_children(alone, 0, list)?;
                self.remove_node(alone)?;
            }
        } else {
            let at = self.before(line.nodes[0]);
            self.insert_at(at, list)?;
            let item = self.new_element("li");
            self.insert_node(list, item, None)?;
            self.gather(line, item)?;
        }
        self.join_lists(host, list)
    }

    fn is_listed(&self, host: NodeId, node: NodeId, tag: &str) -> bool {
        self.nearest(host, node, &["li"]).is_some_and(|item| {
            let list = self.parent_of(item);
            list != host && self.has_tag(list, &[tag])
        })
    }

    fn indent_line(
        &mut self,
        host: NodeId,
        line: &Line,
        quote: &mut Option<NodeId>,
    ) -> Result<(), ScriptError> {
        if let Some(item) = self.nearest(host, line.nodes[0], &["li"]) {
            let outer = self.parent_of(item);
            if outer != host && self.has_tag(outer, LISTS) {
                let name = if self.has_tag(outer, &["ol"]) {
                    "ol"
                } else {
                    "ul"
                };
                let list = self.new_element(name);
                let at = self.before(item);
                self.insert_at(at, list)?;
                self.insert_node(list, item, None)?;
                return self.join_lists(host, list);
            }
        }
        let paragraph = self.own_paragraph(host, line, false)?;
        let first = paragraph.unwrap_or(line.nodes[0]);
        let previous = self.document.borrow().sibling(first, false);
        let into = match quote.filter(|_| paragraph.is_some()) {
            Some(quote) if previous == Some(quote) => quote,
            _ => {
                let quote = self.new_element("blockquote");
                self.document
                    .borrow_mut()
                    .set_attribute(quote, "style", INDENT_STYLE.into());
                let at = self.before(first);
                self.insert_at(at, quote)?;
                quote
            }
        };
        *quote = Some(into);
        match paragraph {
            Some(paragraph) => self.insert_node(into, paragraph, None).map(drop),
            None => self.gather(line, into),
        }
    }

    fn outdent_line(&mut self, host: NodeId, line: &Line) -> Result<(), ScriptError> {
        let first = line.nodes[0];
        let Some(around) = self.nearest(host, first, &["li", "blockquote"]) else {
            return Ok(());
        };
        if self.has_tag(around, &["li"]) {
            return self.lift_item(host, around);
        }
        let mut edges = (first, line.last());
        while self.parent_of(edges.0) != around {
            let parent = self.parent_of(edges.0);
            edges = (parent, parent);
        }
        let parent = self.parent_of(around);
        let alone = self.isolate(edges.0, edges.1, parent)?;
        self.dissolve(host, alone)
    }

    fn alignment(&mut self, node: NodeId) -> &'static str {
        use crate::css::TextAlign;
        self.with_computed_styles(Some(node), |stylesheet, document, state| {
            stylesheet
                .computed_style(document, node, state)
                .map(|(style, _)| match style.text_align {
                    TextAlign::Center | TextAlign::WebkitCenter => "center",
                    TextAlign::Justify => "justify",
                    TextAlign::Right | TextAlign::WebkitRight => "right",
                    TextAlign::Start if style.rtl => "right",
                    TextAlign::End if !style.rtl => "right",
                    _ => "left",
                })
        })
        .unwrap_or("left")
    }

    fn align_line(
        &mut self,
        host: NodeId,
        line: &Line,
        align: &'static str,
    ) -> Result<(), ScriptError> {
        let mut block = self.parent_of(line.nodes[0]);
        if self.alignment(block) == align {
            return Ok(());
        }
        if !self.is_paragraph(host, block) && !self.has_tag(block, &["li"]) {
            let wrapper = self.new_element(self.editables.paragraph());
            let at = self.before(line.nodes[0]);
            self.insert_at(at, wrapper)?;
            self.gather(line, wrapper)?;
            block = wrapper;
        }
        self.set_inline_style(block, "text-align", align, false);
        Ok(())
    }

    fn format_line(
        &mut self,
        host: NodeId,
        line: &Line,
        tag: &'static str,
        made: &mut Option<NodeId>,
    ) -> Result<(), ScriptError> {
        let paragraph = self.own_paragraph(host, line, true)?;
        let first = paragraph.unwrap_or(line.nodes[0]);
        let previous = self.document.borrow().sibling(first, false);
        let into = match *made {
            Some(block) if previous == Some(block) => {
                let line_break = self.new_element("br");
                self.insert_node(block, line_break, None)?;
                block
            }
            _ => {
                let block = self.new_element(tag);
                let style = paragraph.and_then(|paragraph| {
                    let document = self.document.borrow();
                    document.attribute(paragraph, "style").map(str::to_string)
                });
                if let Some(style) = style {
                    self.document
                        .borrow_mut()
                        .set_attribute(block, "style", style);
                }
                let at = self.before(first);
                self.insert_at(at, block)?;
                block
            }
        };
        *made = Some(into);
        match paragraph {
            Some(paragraph) => {
                self.move_children(paragraph, 0, into)?;
                self.remove_node(paragraph)
            }
            None => self.gather(line, into),
        }
    }

    pub(super) fn edit_lines(
        &mut self,
        host: NodeId,
        range: LiveRange,
        edit: &Edit,
    ) -> Result<LiveRange, ScriptError> {
        let mut range = range;
        if !self.holds_leaf(host) {
            let line_break = self.new_element("br");
            self.insert_at(range.start, line_break)?;
            range = LiveRange::collapsed(self.before(line_break));
        }
        let kept = (self.keep_place(range.start), self.keep_place(range.end));
        let lines = self.lines(host, range);
        let mut opens = None;
        if let Edit::List(tag) = edit {
            let listed = lines
                .iter()
                .all(|line| self.is_listed(host, line.nodes[0], tag));
            let mut lifted = Vec::new();
            for line in &lines {
                let item = self.nearest(host, line.nodes[0], &["li"]);
                match item.filter(|_| listed) {
                    Some(item) if !lifted.contains(&item) => {
                        lifted.push(item);
                        self.lift_item(host, item)?;
                    }
                    Some(_) => {}
                    None if listed => {}
                    None => {
                        if item.is_none() && range.start == range.end {
                            opens = Some(line.nodes[0]);
                        }
                        self.list_line(host, line, tag)?;
                    }
                }
            }
        }
        let mut made = None;
        let mut moved: Vec<NodeId> = Vec::new();
        for line in &lines {
            match edit {
                Edit::Indent | Edit::Outdent => {
                    // an item takes the lines and the lists inside it along
                    let carried = {
                        let document = self.document.borrow();
                        document
                            .ancestors(line.nodes[0])
                            .any(|node| moved.contains(&node))
                    };
                    if carried {
                        continue;
                    }
                    moved.extend(self.nearest(host, line.nodes[0], &["li"]));
                    if matches!(edit, Edit::Indent) {
                        self.indent_line(host, line, &mut made)?;
                    } else {
                        self.outdent_line(host, line)?;
                    }
                }
                Edit::Align(align) => self.align_line(host, line, align)?,
                Edit::Block(tag) => self.format_line(host, line, tag, &mut made)?,
                _ => {}
            }
        }
        if let Some(node) = opens {
            let at = self.before(node);
            let at = self.settle(host, at);
            return Ok(LiveRange::collapsed(if self.is_text(at.node) {
                Boundary { offset: 0, ..at }
            } else {
                at
            }));
        }
        Ok(LiveRange {
            start: self.kept_place(host, kept.0),
            end: self.kept_place(host, kept.1),
        })
    }

    // whether every selected line is in a list of that kind or is aligned that way
    pub(super) fn lines_state(&mut self, command: &str) -> bool {
        let Some((host, range)) = self.commanded_range() else {
            return false;
        };
        let lines = self.lines(host, range);
        !lines.is_empty()
            && lines.iter().all(|line| match command {
                "insertorderedlist" => self.is_listed(host, line.nodes[0], "ol"),
                "insertunorderedlist" => self.is_listed(host, line.nodes[0], "ul"),
                _ => {
                    let block = self.parent_of(line.nodes[0]);
                    aligned_by(command) == Some(self.alignment(block))
                }
            })
    }

    pub(super) fn selected_alignment(&mut self) -> &'static str {
        let Some((host, range)) = self.commanded_range() else {
            return "";
        };
        let block = self.block_of(host, range.start.node);
        self.alignment(block)
    }

    // the one block both ends of the selection are in, by name
    pub(super) fn selected_block_format(&mut self) -> String {
        let Some((host, range)) = self.commanded_range() else {
            return String::new();
        };
        let named = |node: NodeId| {
            if node != host && self.has_tag(node, BLOCK_FORMATS) {
                Some(node)
            } else {
                self.tagged_ancestor(host, node, BLOCK_FORMATS)
            }
        };
        let block = named(range.start.node).filter(|&block| named(range.end.node) == Some(block));
        let document = self.document.borrow();
        block
            .and_then(|block| document.element(block))
            .map(|element| element.name.clone())
            .unwrap_or_default()
    }
}

pub(super) fn aligned_by(command: &str) -> Option<&'static str> {
    Some(match command {
        "justifycenter" => "center",
        "justifyright" => "right",
        "justifyfull" => "justify",
        "justifyleft" | "justifynone" => "left",
        _ => return None,
    })
}
