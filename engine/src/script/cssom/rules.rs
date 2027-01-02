// the text of css rules: what kind of rule it is, the parts script edits it by, and how
// browsers write it back

use crate::css::{
    CssItem, closed, next_css_item, next_sheet_item, parses_complex_selector, quote_css_string,
    split_selector_list, without_comments,
};
use crate::font::unescaped;
use crate::script::declarations::DeclarationBlock;

pub(super) struct RuleKind {
    at: &'static str,
    pub(super) number: u16,
    pub(super) interface: &'static str,
}

const fn kind(at: &'static str, number: u16, interface: &'static str) -> RuleKind {
    RuleKind {
        at,
        number,
        interface,
    }
}

static STYLE: RuleKind = kind("", 1, "CSSStyleRule");
static KEYFRAME: RuleKind = kind("", 8, "CSSKeyframeRule");
static NESTED_DECLARATIONS: RuleKind = kind("", 0, "CSSNestedDeclarations");
static LAYER_STATEMENT: RuleKind = kind("@layer", 0, "CSSLayerStatementRule");
static UNKNOWN: RuleKind = kind("", 0, "CSSRule");

// the type numbers of CSSRule, and the interface each at-rule answers to
static AT_RULES: [RuleKind; 20] = [
    kind("@charset", 2, "CSSCharsetRule"),
    kind("@import", 3, "CSSImportRule"),
    kind("@media", 4, "CSSMediaRule"),
    kind("@font-face", 5, "CSSFontFaceRule"),
    kind("@page", 6, "CSSPageRule"),
    kind("@keyframes", 7, "CSSKeyframesRule"),
    kind("@-webkit-keyframes", 7, "CSSKeyframesRule"),
    kind("@namespace", 10, "CSSNamespaceRule"),
    kind("@counter-style", 11, "CSSCounterStyleRule"),
    kind("@font-feature-values", 14, "CSSFontFeatureValuesRule"),
    kind("@font-palette-values", 0, "CSSFontPaletteValuesRule"),
    kind("@property", 0, "CSSPropertyRule"),
    kind("@view-transition", 0, "CSSViewTransitionRule"),
    kind("@position-try", 0, "CSSPositionTryRule"),
    kind("@function", 0, "CSSFunctionRule"),
    kind("@supports", 12, "CSSSupportsRule"),
    kind("@layer", 0, "CSSLayerBlockRule"),
    kind("@container", 0, "CSSContainerRule"),
    kind("@scope", 0, "CSSScopeRule"),
    kind("@starting-style", 0, "CSSStartingStyleRule"),
];

pub(super) fn interfaces() -> impl Iterator<Item = &'static str> {
    [&STYLE, &KEYFRAME, &NESTED_DECLARATIONS, &LAYER_STATEMENT]
        .into_iter()
        .chain(
            AT_RULES
                .iter()
                .filter(|kind| kind.at != "@-webkit-keyframes"),
        )
        .map(|kind| kind.interface)
}

// where a rule stands, which decides what its text means
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Context {
    Top,
    // inside a style rule, where selectors are relative to it
    Nested,
    Keyframes,
}

impl RuleKind {
    pub(super) fn of(source: &str, context: Context) -> &'static Self {
        if !source.starts_with('@') {
            return match first_item(source, context) {
                Some(CssItem::Block { header, .. }) if !names_custom_property(header) => {
                    if context == Context::Keyframes {
                        &KEYFRAME
                    } else {
                        &STYLE
                    }
                }
                _ => &NESTED_DECLARATIONS,
            };
        }
        let (name, _) = at_rule(source);
        if name == "@layer" && !source.contains('{') {
            return &LAYER_STATEMENT;
        }
        (AT_RULES.iter())
            .find(|kind| kind.at == name)
            .unwrap_or(&UNKNOWN)
    }

    pub(super) fn groups(&self) -> bool {
        matches!(
            self.interface,
            "CSSMediaRule"
                | "CSSSupportsRule"
                | "CSSLayerBlockRule"
                | "CSSContainerRule"
                | "CSSScopeRule"
                | "CSSStartingStyleRule"
        )
    }

    // where the rules inside one of this kind stand, for the kinds that hold rules
    pub(super) fn inner(&self, context: Context) -> Option<Context> {
        match self.interface {
            "CSSStyleRule" => Some(Context::Nested),
            "CSSKeyframesRule" => Some(Context::Keyframes),
            _ => self.groups().then_some(context),
        }
    }

    // whether its block holds descriptors, which need not be properties
    fn describes(&self) -> bool {
        matches!(
            self.interface,
            "CSSFontFaceRule"
                | "CSSPageRule"
                | "CSSCounterStyleRule"
                | "CSSFontPaletteValuesRule"
                | "CSSPropertyRule"
                | "CSSViewTransitionRule"
        )
    }

    // whether script reads and writes its declarations through a style object
    pub(super) fn styles(&self) -> bool {
        self.describes()
            || matches!(
                self.interface,
                "CSSStyleRule" | "CSSKeyframeRule" | "CSSNestedDeclarations" | "CSSPositionTryRule"
            )
    }

    pub(super) fn block(&self, text: &str) -> DeclarationBlock {
        if self.describes() {
            DeclarationBlock::descriptors(text)
        } else {
            DeclarationBlock::parse(text)
        }
    }
}

fn first_item(text: &str, context: Context) -> Option<CssItem<'_>> {
    match context {
        Context::Top => next_sheet_item(text, &mut 0),
        _ => next_css_item(text, &mut 0),
    }?
    .ok()
}

fn names_custom_property(header: &str) -> bool {
    header.starts_with("--") && header.contains(':')
}

// an at-rule's lowercase name and what follows it up to its block or semicolon
fn at_rule(text: &str) -> (String, String) {
    let head = match next_css_item(text, &mut 0) {
        Some(Ok(CssItem::Block { header, .. } | CssItem::Statement(header))) => header,
        _ => text,
    };
    let end = (head.char_indices().skip(1))
        .find(|(_, letter)| !letter.is_alphanumeric() && !matches!(letter, '-' | '_'))
        .map_or(head.len(), |(at, _)| at);
    (
        head[..end].to_ascii_lowercase(),
        head[end..].split_whitespace().collect::<Vec<_>>().join(" "),
    )
}

// what a grouping or named rule says between its at-keyword and its block or semicolon
pub(super) fn rule_prelude(text: &str) -> String {
    let (name, prelude) = at_rule(text);
    if name == "@media" {
        media_text(&prelude)
    } else {
        prelude
    }
}

// a list of media queries as browsers write it, with one space after each comma and colon
pub(in crate::script) fn media_text(source: &str) -> String {
    let mut text = String::with_capacity(source.len());
    for word in source.split_whitespace() {
        if !text.is_empty() && !text.ends_with('(') && !word.starts_with([',', ':', ')']) {
            text.push(' ');
        }
        for letter in word.chars() {
            if text.ends_with([',', ':']) {
                text.push(' ');
            }
            text.push(letter);
        }
    }
    text
}

pub(super) fn media_queries(text: &str) -> Vec<String> {
    (media_text(text).split(','))
        .map(|query| query.trim().to_string())
        .filter(|query| !query.is_empty())
        .collect()
}

// the scoping root and limit of an @scope prelude such as "(.card) to (.content)"
pub(super) fn scope_limits(prelude: &str) -> (Option<String>, Option<String>) {
    let bracketed = |text: &str| -> Option<(String, String)> {
        let inner = text.trim_start().strip_prefix('(')?;
        let mut depth = 1;
        let close = inner.char_indices().find_map(|(index, character)| {
            match character {
                '(' => depth += 1,
                ')' => depth -= 1,
                _ => {}
            }
            (depth == 0).then_some(index)
        })?;
        Some((
            inner[..close].trim().to_string(),
            inner[close + 1..].to_string(),
        ))
    };
    let (start, rest) = match bracketed(prelude) {
        Some((start, rest)) => (Some(start), rest),
        None => (None, prelude.to_string()),
    };
    let end = rest
        .trim_start()
        .strip_prefix("to")
        .and_then(bracketed)
        .map(|(end, _)| end);
    (start, end)
}

// the top-level rules of a sheet's text: comments dropped, each rule through its closing
// brace, or through its semicolon for a statement such as @import
pub(super) fn split_rules(text: &str) -> Vec<String> {
    let text = without_comments(text);
    let text = closed(&text);
    let mut rules = Vec::new();
    let mut cursor = 0;
    while let Some(rule) = next_rule(&text, &mut cursor) {
        rules.push(rule);
    }
    rules.retain(|rule| is_known(rule, Context::Top));
    rules
}

fn next_rule(text: &str, cursor: &mut usize) -> Option<String> {
    Some(match next_sheet_item(text, cursor)?.ok()? {
        CssItem::Statement(statement) => format!("{statement};"),
        CssItem::Block { header, .. } => {
            let start = header.as_ptr() as usize - text.as_ptr() as usize;
            text[start..*cursor].to_string()
        }
    })
}

// the one rule in a text given to insertRule of a sheet, if that is all there is in it
pub(super) fn single_rule(text: &str) -> Option<String> {
    let text = without_comments(text);
    let text = closed(&text);
    let mut cursor = 0;
    let rule = next_rule(&text, &mut cursor)?;
    (text[cursor..].trim().is_empty() && is_known(&rule, Context::Top)).then_some(rule)
}

// whether a rule is one browsers keep, which one with a selector or a name they do not know is
// not
fn is_known(rule: &str, context: Context) -> bool {
    let kind = RuleKind::of(rule, context);
    match kind.interface {
        "CSSStyleRule" => match first_item(rule, context) {
            Some(CssItem::Block { header, .. }) => is_selector(header, context == Context::Nested),
            _ => false,
        },
        "CSSRule" | "CSSCharsetRule" => false,
        _ => true,
    }
}

// a rule taken apart: what comes before its block, the declarations it holds itself, and the
// rules inside it
pub(super) struct Parts {
    pub(super) header: String,
    pub(super) own: String,
    pub(super) children: Vec<String>,
}

impl Parts {
    pub(super) fn parse(source: &str, kind: &RuleKind, context: Context) -> Self {
        let mut parts = Self {
            header: String::new(),
            own: String::new(),
            children: Vec::new(),
        };
        if kind.interface == "CSSNestedDeclarations" {
            parts.own = source.to_string();
            return parts;
        }
        let body = match next_css_item(source, &mut 0) {
            Some(Ok(CssItem::Block { header, body })) => {
                parts.header = header.to_string();
                body
            }
            Some(Ok(CssItem::Statement(header))) => {
                parts.header = header.to_string();
                return parts;
            }
            _ => return parts,
        };
        let inner = kind.inner(context);
        let mut run = String::new();
        let mut cursor = 0;
        while let Some(Ok(item)) = next_css_item(body, &mut cursor) {
            let child = match item {
                CssItem::Statement(text) if text.starts_with('@') => format!("{text};"),
                CssItem::Statement(text) => {
                    run.push_str(text);
                    run.push_str("; ");
                    continue;
                }
                CssItem::Block { header, body } if names_custom_property(header) => {
                    run.push_str(&format!("{header} {{{body}}}; "));
                    continue;
                }
                CssItem::Block { header, body } => format!("{header} {{{body}}}"),
            };
            parts.take_run(&mut run, kind, inner);
            if inner.is_none_or(|inner| is_known(&child, inner)) {
                parts.children.push(child);
            }
        }
        parts.take_run(&mut run, kind, inner);
        parts
    }

    // declarations before a style rule's first nested rule are its own, and later ones stand
    // among the rules as one of them
    fn take_run(&mut self, run: &mut String, kind: &RuleKind, inner: Option<Context>) {
        let run = std::mem::take(run);
        if inner.is_none() || kind.interface == "CSSStyleRule" && self.children.is_empty() {
            self.own.push_str(&run);
        } else if (inner == Some(Context::Nested) || kind.interface == "CSSScopeRule")
            && !DeclarationBlock::parse(&run).declarations().is_empty()
        {
            self.children.push(run.trim_end().to_string());
        }
    }

    // the rule as the cascade reads it
    pub(super) fn source(&self, kind: &RuleKind) -> String {
        if kind.interface == "CSSNestedDeclarations" {
            return self.own.clone();
        }
        let own = self.own.trim_end();
        format!("{} {{ {own} {} }}", self.header, self.children.join(" "))
    }

    // the rule as cssText gives it
    pub(super) fn text(&self, kind: &RuleKind, context: Context) -> String {
        let own = kind.block(&self.own).text();
        let header = match kind.interface {
            "CSSNestedDeclarations" => return own,
            "CSSStyleRule" => selector_text(&self.header, context == Context::Nested),
            "CSSKeyframeRule" => keyframe_keys(&self.header),
            _ => {
                let (name, _) = at_rule(&self.header);
                format!("{name} {}", rule_prelude(&self.header))
                    .trim_end()
                    .to_string()
            }
        };
        let inner = kind.inner(context);
        let children = self.children.iter().map(|child| match inner {
            Some(inner) => rule_text(child, inner),
            None => child.clone(),
        });
        let lines: Vec<String> = (!own.is_empty())
            .then_some(own)
            .into_iter()
            .chain(children)
            .collect();
        if kind.styles() && self.children.is_empty() {
            return match lines.first() {
                Some(own) => format!("{header} {{ {own} }}"),
                None => format!("{header} {{ }}"),
            };
        }
        let mut text = format!("{header} {{");
        if kind.interface == "CSSKeyframesRule" {
            text.push(' ');
        }
        for line in lines {
            text.push_str("\n  ");
            text.push_str(&line);
        }
        text.push_str("\n}");
        text
    }
}

// a rule as browsers write it back: a style rule as `selector { property: value; }`
pub(super) fn rule_text(source: &str, context: Context) -> String {
    let kind = RuleKind::of(source, context);
    if kind.inner(context).is_none() && !kind.styles() {
        return source.trim().to_string();
    }
    Parts::parse(source, kind, context).text(kind, context)
}

// the keys of a keyframe rule, as percentages
pub(super) fn keyframe_keys(text: &str) -> String {
    let key = |key: &str| match key.trim() {
        key if key.eq_ignore_ascii_case("from") => "0%".to_string(),
        key if key.eq_ignore_ascii_case("to") => "100%".to_string(),
        key => key.to_string(),
    };
    text.split(',').map(key).collect::<Vec<_>>().join(", ")
}

pub(super) fn is_keyframe_selector(text: &str) -> bool {
    keyframe_keys(text).split(", ").all(|key| {
        (key.strip_suffix('%'))
            .and_then(|number| number.parse::<f64>().ok())
            .is_some_and(|number| (0.0..=100.0).contains(&number))
    })
}

pub(super) fn is_selector(text: &str, nested: bool) -> bool {
    split_selector_list(text).is_ok_and(|parts| {
        !parts.is_empty()
            && (parts.iter()).all(|part| {
                !part.trim().is_empty() && parses_complex_selector(&complex_text(part, nested))
            })
    })
}

// a selector list as selectorText gives it; one inside a style rule says where its parent goes
pub(super) fn selector_text(source: &str, nested: bool) -> String {
    let parts = split_selector_list(source).unwrap_or_else(|_| vec![source]);
    (parts.iter())
        .map(|part| complex_text(part, nested))
        .collect::<Vec<_>>()
        .join(", ")
}

fn complex_text(source: &str, nested: bool) -> String {
    let mut text = String::with_capacity(source.len());
    let mut rest = source.trim();
    let mut space = false;
    while let Some(letter) = rest.chars().next() {
        let after = &rest[letter.len_utf8()..];
        if letter.is_whitespace() {
            space = true;
            rest = after;
            continue;
        }
        let combines = matches!(letter, '>' | '+' | '~');
        if (std::mem::take(&mut space) || combines) && !text.is_empty() && !text.ends_with(' ') {
            text.push(' ');
        }
        let taken = match letter {
            '\\' => 1 + after.chars().next().map_or(0, char::len_utf8),
            '[' | '(' => enclosed(rest),
            ':' => {
                let name = after.trim_start_matches(':');
                rest.len() - name.len() + word_length(name)
            }
            _ => letter.len_utf8(),
        };
        let piece = &rest[..taken];
        rest = &rest[taken..];
        match letter {
            '[' => text.push_str(&attribute_text(piece)),
            ':' => {
                let name = piece.trim_start_matches(':').to_ascii_lowercase();
                let element = piece.starts_with("::")
                    || matches!(&*name, "before" | "after" | "first-line" | "first-letter");
                text.push_str(if element { "::" } else { ":" });
                text.push_str(&name);
                if rest.starts_with('(') {
                    let argument = &rest[..enclosed(rest)];
                    rest = &rest[argument.len()..];
                    let inside = argument[1..].strip_suffix(')').unwrap_or(&argument[1..]);
                    let selects = matches!(
                        &*name,
                        "is" | "where" | "not" | "has" | "host" | "slotted" | "host-context"
                    );
                    text.push('(');
                    if selects {
                        text.push_str(&selector_text(inside, false));
                    } else {
                        text.push_str(inside.trim());
                    }
                    text.push(')');
                }
            }
            _ => text.push_str(piece),
        }
        if combines {
            text.push(' ');
        }
    }
    if nested && !text.contains('&') {
        text.insert_str(0, "& ");
    }
    text
}

fn word_length(text: &str) -> usize {
    text.find(|letter: char| !letter.is_alphanumeric() && !matches!(letter, '-' | '_'))
        .unwrap_or(text.len())
}

// the length of the bracketed text a selector goes on with, brackets included
fn enclosed(text: &str) -> usize {
    let mut depth = 0;
    let mut quote = None;
    let mut letters = text.char_indices();
    while let Some((at, letter)) = letters.next() {
        match (letter, quote) {
            ('\\', _) => {
                letters.next();
            }
            (_, Some(open)) => {
                if letter == open {
                    quote = None;
                }
            }
            ('"' | '\'', None) => quote = Some(letter),
            ('(' | '[', None) => depth += 1,
            (')' | ']', None) => {
                depth -= 1;
                if depth == 0 {
                    return at + 1;
                }
            }
            _ => {}
        }
    }
    text.len()
}

// an attribute selector with its value in double quotes
fn attribute_text(source: &str) -> String {
    let inside = source[1..].strip_suffix(']').unwrap_or(&source[1..]);
    let Some((name, value)) = inside.split_once('=') else {
        return format!("[{}]", inside.trim());
    };
    let name: String = name.split_whitespace().collect();
    let mut letters = value.trim().chars().peekable();
    let quote = letters.next_if(|letter| matches!(letter, '"' | '\''));
    let mut value = String::new();
    while let Some(letter) = letters.next()
        && quote.map_or(!letter.is_whitespace(), |quote| letter != quote)
    {
        value.extend(unescaped(letter, &mut letters));
    }
    let value = quote_css_string(&value);
    let flag: String = letters.collect();
    match flag.trim() {
        "" => format!("[{name}={value}]"),
        flag => format!("[{name}={value} {flag}]"),
    }
}

// the one keyframe in a text given to appendRule
pub(super) fn keyframe_rule(text: &str) -> Option<String> {
    let clean = without_comments(text);
    let mut cursor = 0;
    let Some(Ok(CssItem::Block { header, body })) = next_css_item(&clean, &mut cursor) else {
        return None;
    };
    let only = next_css_item(&clean, &mut cursor).is_none();
    (only && is_keyframe_selector(header)).then(|| format!("{header} {{{body}}}"))
}

// the one rule in a text given to insertRule of a rule that holds others, or the name and
// message of the exception for a text it may not hold
pub(super) fn insertable(text: &str, inner: Context) -> Result<String, (&'static str, String)> {
    let invalid = || {
        let message = format!("the rule '{text}' is invalid and cannot be parsed.");
        Err(("SyntaxError", message))
    };
    let clean = without_comments(text);
    let clean = clean.trim();
    let nested = inner == Context::Nested;
    let mut cursor = 0;
    let source = match next_css_item(clean, &mut cursor) {
        Some(Ok(CssItem::Block { header, body })) if !names_custom_property(header) => {
            format!("{header} {{{body}}}")
        }
        Some(Ok(CssItem::Statement(statement))) if statement.starts_with('@') => {
            format!("{statement};")
        }
        Some(Ok(_)) if nested && !DeclarationBlock::parse(clean).declarations().is_empty() => {
            return Ok(format!("{};", clean.trim_end_matches(';')));
        }
        _ => return invalid(),
    };
    if !clean[cursor..].trim().is_empty() {
        return invalid();
    }
    let kind = RuleKind::of(&source, inner);
    if matches!(kind.at, "@import" | "@namespace" | "@charset") {
        let message = format!(
            "'{}' rules cannot be inserted inside a group rule.",
            kind.at
        );
        return Err(("HierarchyRequestError", message));
    }
    let styles = kind.interface == "CSSStyleRule";
    if nested && !kind.groups() && !styles {
        return Err((
            "HierarchyRequestError",
            "Only conditional nested group rules, style rules, @scope rules,@apply rules, @private rules, and nested declaration rules may be nested.".to_string(),
        ));
    }
    if styles && !is_selector(&Parts::parse(&source, kind, inner).header, nested) {
        return invalid();
    }
    Ok(source)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rules_split_and_serialize_as_browsers_write_them() {
        assert_eq!(
            split_rules(
                "/* a */ .x{color:red} @import url(a.css); @media (min-width: 1px) { .y { top: 0 } }"
            ),
            [
                ".x{color:red}",
                "@import url(a.css);",
                "@media (min-width: 1px) { .y { top: 0 } }"
            ]
        );
        assert_eq!(
            split_rules("@tailwind base; p, _::-moz-x { top: 0 } @foo { a { top: 0 } } b { top: 0"),
            ["b { top: 0}"]
        );
        assert_eq!(
            split_rules(r#".url\(\"a\"\){top:0}.it\'s{left:0}.y{color:red}"#),
            [
                r#".url\(\"a\"\){top:0}"#,
                r".it\'s{left:0}",
                ".y{color:red}"
            ]
        );
        // what is broken takes no more with it than in other browsers
        for (source, rules) in [
            (
                ".a{top:0} .x ({ b }) => if (c){return `d:0;} .b{top:0}",
                &[".a{top:0}", ".b{top:0}"][..],
            ),
            (".x [y {top:0} .a{top:0}] {top:0} .b{top:0}", &[".b{top:0}"]),
            (".x } .a{top:0} .b{top:0}", &[".b{top:0}"]),
            (
                ".a{top:0;;};.x{top:0}.b{top:0}",
                &[".a{top:0;;}", ".b{top:0}"],
            ),
            (
                ".a{width:calc(1px} .x{top:0} ) ;} .b{top:0}",
                &[".a{width:calc(1px} .x{top:0} ) ;}", ".b{top:0}"],
            ),
            (
                ".a{content:'x\n} .b{top:0}",
                &[".a{content:'x\n}", ".b{top:0}"],
            ),
            (
                ".a{background:url(x'y;)} .url{top:0}[url]{top:0}.b{top:0}",
                &[
                    ".a{background:url(x'y;)}",
                    ".url{top:0}",
                    "[url]{top:0}",
                    ".b{top:0}",
                ],
            ),
            ("<!-- .a{top:0} --> .b{top:0}", &[".a{top:0}", ".b{top:0}"]),
            (".a{top:0;.b{", &[".a{top:0;.b{}}"]),
        ] {
            assert_eq!(split_rules(source), rules, "{source}");
        }
        for (source, rule) in [
            (" .a{top:0} /* x */ ", Some(".a{top:0}")),
            (".a{top:0", Some(".a{top:0}")),
            ("@layer a;", Some("@layer a;")),
            (".a{top:0};", None),
            (".a{top:0}}", None),
            (".a{top:0} .b{top:0}", None),
            (".x ({ b }) => if (c){return `d:0;}", None),
            ("top:0", None),
            ("", None),
        ] {
            assert_eq!(single_rule(source).as_deref(), rule, "{source}");
        }
        for (source, text) in [
            (
                ".x{color:red;margin : 0  auto}",
                ".x { color: red; margin: 0px auto; }",
            ),
            ("a   b{}", "a b { }"),
            (
                "@media print{.a{top:1px}}",
                "@media print {\n  .a { top: 1px; }\n}",
            ),
            ("@media(min-width:1px){}", "@media (min-width: 1px) {\n}"),
            (
                "@keyframes k{from,50%{top:1px}to{top:2px}}",
                "@keyframes k { \n  0%, 50% { top: 1px; }\n  100% { top: 2px; }\n}",
            ),
            (
                "@font-face{font-family:X;src:url(\"x;y.woff\")}",
                "@font-face { font-family: X; src: url(\"x;y.woff\"); }",
            ),
            ("@import url(a.css);", "@import url(a.css);"),
            (
                "@property --x{syntax:\"<length>\";inherits:false;initial-value:0px}",
                "@property --x { syntax: \"<length>\"; inherits: false; initial-value: 0px; }",
            ),
            (".a{--x: {b:c};top:0}", ".a { --x: {b:c}; top: 0px; }"),
            (
                ".a{color:red;&:hover{color:blue}.b{top:1px}left:1px;@media print{top:2px}}",
                ".a {\n  color: red;\n  &:hover { color: blue; }\n  & .b { top: 1px; }\n  left: 1px;\n  @media print {\n  top: 2px;\n}\n}",
            ),
            (
                ".a{top:0;{left:0}..x{left:0}@foo{left:0}& b{left:0}}",
                ".a {\n  top: 0px;\n  & b { left: 0px; }\n}",
            ),
        ] {
            assert_eq!(rule_text(source, Context::Top), text);
            assert_eq!(rule_text(text, Context::Top), text);
        }
    }

    #[test]
    fn selectors_are_written_one_way() {
        for (source, text) in [
            ("a>b , .c  +  d", "a > b, .c + d"),
            ("[a=b][c = 'd e' i][f]", "[a=\"b\"][c=\"d e\" i][f]"),
            (r#"[a=\ b][c='"' s]"#, r#"[a=" b"][c="\"" s]"#),
            ("p:before,p::AFTER", "p::before, p::after"),
            (
                ":not( .a,.b>i ):nth-child( 2n+1 )",
                ":not(.a, .b > i):nth-child(2n+1)",
            ),
            (".a\\:b\\>c", ".a\\:b\\>c"),
        ] {
            assert_eq!(selector_text(source, false), text);
        }
        assert_eq!(selector_text("> i, .n, &.m", true), "& > i, & .n, &.m");
        assert!(is_selector("> i, .n:hover", true));
        assert!(!is_selector("a,,b", false) && !is_selector("..x", false));
    }
}
