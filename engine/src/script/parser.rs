// a recursive-descent parser for ECMAScript 2022 scripts and modules; tokens are scanned
// on demand into a buffer, so arrow functions are found by trying the parameter grammar
// and rewinding, and regular expressions and template continuations are rescanned in place

use super::ScriptError;
use super::ast::*;
use super::lexer::{Lexer, Token, TokenKind};
use crate::hashing::{HashMap, HashSet};
use std::rc::Rc;

#[inline]
fn is_keyword(name: &str) -> bool {
    matches!(
        name.as_bytes(),
        b"do"
            | b"if"
            | b"in"
            | b"for"
            | b"new"
            | b"try"
            | b"var"
            | b"case"
            | b"else"
            | b"enum"
            | b"null"
            | b"this"
            | b"true"
            | b"void"
            | b"with"
            | b"break"
            | b"catch"
            | b"class"
            | b"const"
            | b"false"
            | b"super"
            | b"throw"
            | b"while"
            | b"yield"
            | b"delete"
            | b"export"
            | b"import"
            | b"return"
            | b"switch"
            | b"typeof"
            | b"default"
            | b"extends"
            | b"finally"
            | b"continue"
            | b"debugger"
            | b"function"
            | b"instanceof"
    )
}

#[inline]
fn is_strict_reserved(name: &str) -> bool {
    matches!(
        name.as_bytes(),
        b"let"
            | b"public"
            | b"static"
            | b"package"
            | b"private"
            | b"interface"
            | b"protected"
            | b"implements"
    )
}

#[derive(Clone, Copy, Default)]
struct Context {
    in_function: bool,
    allow_new_target: bool,
    in_async: bool,
    in_generator: bool,
    disallow_yield_expr: bool,
    disallow_await_expr: bool,
    in_class_field: bool,
    disallow_arguments: bool,
    // a class static block reserves await up to the next function, arrow parameters included
    in_static_block: bool,
    allow_super_call: bool,
    allow_super_member: bool,
    strict: bool,
    module: bool,
}

pub(super) struct Parser<'a> {
    lexer: Lexer<'a>,
    tokens: Vec<Token>,
    position: usize,
    previous_end: usize,
    context: Context,
    // active labels enclosing the current statement within the current function/script
    labels: Vec<Name>,
    // the context of the first call of a name eval in the function being parsed
    eval_context: Option<EvalContext>,
    // whether the function being parsed, or an arrow in it, has named arguments so far
    names_arguments: bool,
    // how many places being tried may still be gone back to
    held: usize,
    // incremented whenever tokens/lexer are truncated and rescanned in place
    rescan_count: usize,
    // memoized byte offsets where try_arrow already failed under the same async/generator state
    failed_arrows: HashSet<(usize, bool, bool, bool)>,
    // set when an object literal holds CoverInit or a duplicate __proto__ needing final check
    needs_object_validation: bool,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Precedence {
    Lowest,
    Coalesce,
    LogicalOr,
    LogicalAnd,
    BitOr,
    BitXor,
    BitAnd,
    Equality,
    Relational,
    Shift,
    Additive,
    Multiplicative,
    Exponent,
}

impl Precedence {
    fn rank(self) -> u8 {
        self as u8
    }
}

enum BinaryKind {
    Binary(BinaryOperator),
    Logical(LogicalOperator),
}

fn binary_operator(token: &TokenKind, allow_in: bool) -> Option<(Precedence, BinaryKind)> {
    use BinaryOperator::*;
    let (precedence, kind) = match token {
        TokenKind::Punct(punct) => match *punct {
            "??" => (
                Precedence::Coalesce,
                BinaryKind::Logical(LogicalOperator::Nullish),
            ),
            "||" => (
                Precedence::LogicalOr,
                BinaryKind::Logical(LogicalOperator::Or),
            ),
            "&&" => (
                Precedence::LogicalAnd,
                BinaryKind::Logical(LogicalOperator::And),
            ),
            "|" => (Precedence::BitOr, BinaryKind::Binary(BitOr)),
            "^" => (Precedence::BitXor, BinaryKind::Binary(BitXor)),
            "&" => (Precedence::BitAnd, BinaryKind::Binary(BitAnd)),
            "==" => (Precedence::Equality, BinaryKind::Binary(Equal)),
            "!=" => (Precedence::Equality, BinaryKind::Binary(NotEqual)),
            "===" => (Precedence::Equality, BinaryKind::Binary(StrictEqual)),
            "!==" => (Precedence::Equality, BinaryKind::Binary(StrictNotEqual)),
            "<" => (Precedence::Relational, BinaryKind::Binary(Less)),
            "<=" => (Precedence::Relational, BinaryKind::Binary(LessEqual)),
            ">" => (Precedence::Relational, BinaryKind::Binary(Greater)),
            ">=" => (Precedence::Relational, BinaryKind::Binary(GreaterEqual)),
            "<<" => (Precedence::Shift, BinaryKind::Binary(ShiftLeft)),
            ">>" => (Precedence::Shift, BinaryKind::Binary(ShiftRight)),
            ">>>" => (Precedence::Shift, BinaryKind::Binary(ShiftRightUnsigned)),
            "+" => (Precedence::Additive, BinaryKind::Binary(Add)),
            "-" => (Precedence::Additive, BinaryKind::Binary(Subtract)),
            "*" => (Precedence::Multiplicative, BinaryKind::Binary(Multiply)),
            "/" => (Precedence::Multiplicative, BinaryKind::Binary(Divide)),
            "%" => (Precedence::Multiplicative, BinaryKind::Binary(Remainder)),
            "**" => (Precedence::Exponent, BinaryKind::Binary(Exponent)),
            _ => return None,
        },
        TokenKind::Identifier(word) => match word.as_str() {
            "instanceof" => (Precedence::Relational, BinaryKind::Binary(InstanceOf)),
            "in" if allow_in => (Precedence::Relational, BinaryKind::Binary(In)),
            _ => return None,
        },
        _ => return None,
    };
    Some((precedence, kind))
}

fn assign_operator(punct: &str) -> Option<AssignOperator> {
    use BinaryOperator::*;
    Some(match punct {
        "=" => AssignOperator::Assign,
        "+=" => AssignOperator::Binary(Add),
        "-=" => AssignOperator::Binary(Subtract),
        "*=" => AssignOperator::Binary(Multiply),
        "/=" => AssignOperator::Binary(Divide),
        "%=" => AssignOperator::Binary(Remainder),
        "**=" => AssignOperator::Binary(Exponent),
        "<<=" => AssignOperator::Binary(ShiftLeft),
        ">>=" => AssignOperator::Binary(ShiftRight),
        ">>>=" => AssignOperator::Binary(ShiftRightUnsigned),
        "&=" => AssignOperator::Binary(BitAnd),
        "|=" => AssignOperator::Binary(BitOr),
        "^=" => AssignOperator::Binary(BitXor),
        "&&=" => AssignOperator::Logical(LogicalOperator::And),
        "||=" => AssignOperator::Logical(LogicalOperator::Or),
        "??=" => AssignOperator::Logical(LogicalOperator::Nullish),
        _ => return None,
    })
}

// property keys written as numbers use the number's canonical string
pub(super) fn number_key(value: f64) -> Name {
    super::operations::number_to_string(value).into()
}

// the hidden bindings a block with using declarations disposes through, names no script can write
const USING_SCOPE: &str = "%using";
const USING_ERROR: &str = "%usingerror";
const USING_VALUE: &str = "%usingvalue";

// whether a statement list declares with using, and whether any of it is await using
fn using_kind(body: &[Stmt]) -> Option<bool> {
    let mut found = None;
    for statement in body {
        if let Stmt::Declaration { declarators, .. } = statement {
            for declarator in declarators {
                if let Some(Expr::Disposal(Disposal::Use { asynchronous }, _)) = &declarator.init {
                    found = Some(found.unwrap_or(false) || *asynchronous);
                }
            }
        }
    }
    found
}

fn using_declarators(declarators: Vec<Declarator>, asynchronous: bool) -> Vec<Declarator> {
    declarators
        .into_iter()
        .map(|Declarator { target, init }| Declarator {
            target,
            init: init.map(|init| {
                Expr::Disposal(
                    Disposal::Use { asynchronous },
                    vec![Expr::Identifier(USING_SCOPE.into()), init],
                )
            }),
        })
        .collect()
}

// a list holding using declarations runs inside a try whose catch disposes with the error and
// whose finally disposes on every other way out
fn wrap_using(body: Vec<Stmt>, asynchronous: bool) -> Vec<Stmt> {
    let end = |error: bool| {
        let mut arguments = vec![Expr::Identifier(USING_SCOPE.into())];
        if error {
            arguments.push(Expr::Identifier(USING_ERROR.into()));
        }
        let end = Expr::Disposal(Disposal::End { error }, arguments);
        Stmt::Expression(if asynchronous {
            Expr::Await(Box::new(end))
        } else {
            end
        })
    };
    vec![
        Stmt::Declaration {
            kind: DeclarationKind::Const,
            declarators: vec![Declarator {
                target: Pattern::Identifier(USING_SCOPE.into()),
                init: Some(Expr::Disposal(Disposal::Scope { asynchronous }, Vec::new())),
            }],
        },
        Stmt::Try {
            block: body,
            handler: Some(CatchClause {
                param: Some(Pattern::Identifier(USING_ERROR.into())),
                body: vec![end(true)],
            }),
            finalizer: Some(vec![end(false)]),
        },
    ]
}

fn with_using(body: Vec<Stmt>) -> Vec<Stmt> {
    match using_kind(&body) {
        Some(asynchronous) => wrap_using(body, asynchronous),
        None => body,
    }
}

impl<'a> Parser<'a> {
    pub(super) fn new(source: &'a str) -> Self {
        Self::from_lexer(Lexer::new(source))
    }

    pub(super) fn from_lexer(lexer: Lexer<'a>) -> Self {
        Self {
            lexer,
            tokens: Vec::new(),
            position: 0,
            previous_end: 0,
            context: Context::default(),
            labels: Vec::new(),
            eval_context: None,
            names_arguments: false,
            held: 0,
            rescan_count: 0,
            failed_arrows: HashSet::default(),
            needs_object_validation: false,
        }
    }

    pub(super) fn new_module(source: &'a str) -> Self {
        Self {
            lexer: Lexer::new_module(source),
            tokens: Vec::new(),
            position: 0,
            previous_end: 0,
            context: Context::default(),
            labels: Vec::new(),
            eval_context: None,
            names_arguments: false,
            held: 0,
            rescan_count: 0,
            failed_arrows: HashSet::default(),
            needs_object_validation: false,
        }
    }

    pub(super) fn parse_script(mut self) -> Result<Script, ScriptError> {
        let (body, strict, _) = self.parse_body_with_directives(true)?;
        self.expect_eof()?;
        self.check_declarations(&[body.as_slice()], None, true, false)?;
        if self.needs_object_validation {
            validate_statements(&body)?;
        }
        if using_kind(&body).is_some() {
            return Err(self.error_here("using declarations belong in a block, function or module"));
        }
        Ok(Script { body, strict })
    }

    pub(super) fn parse_module(mut self) -> Result<Module, ScriptError> {
        self.context.strict = true;
        self.context.module = true;
        self.context.in_async = true;
        let mut items = Vec::new();
        while !self.at_eof()? {
            if self.is_word("import")? && !matches!(self.peek_punct_at(1)?, Some("(" | ".")) {
                items.push(ModuleItem::Statement(Stmt::Position(self.offset()?)));
                items.push(ModuleItem::Import(self.parse_import()?));
            } else if self.is_word("export")? {
                items.push(ModuleItem::Statement(Stmt::Position(self.offset()?)));
                self.bump()?;
                items.extend(self.parse_export()?);
            } else {
                items.push(ModuleItem::Statement(Stmt::Position(self.offset()?)));
                let statement = self.parse_statement_list_item()?;
                items.push(ModuleItem::Statement(statement));
            }
        }
        validate_module(&items, self.needs_object_validation)?;
        Ok(Module { items })
    }

    // parses an expression on its own, as the Function constructor and template tests need
    pub(super) fn parse_standalone_expression(mut self) -> Result<Expr, ScriptError> {
        let expression = self.parse_expression(true)?;
        self.expect_eof()?;
        if self.needs_object_validation {
            validate_expression(&expression)?;
        }
        Ok(expression)
    }

    // ---- token access ----

    #[inline]
    fn fill(&mut self, offset: usize) -> Result<(), ScriptError> {
        if self.position + offset >= self.tokens.len() {
            self.fill_until(offset)?;
        }
        Ok(())
    }

    fn fill_until(&mut self, offset: usize) -> Result<(), ScriptError> {
        // speculative arrow parameters can still rewind the cursor
        if self.position >= 128 && self.held == 0 {
            crate::host::between::pause();
            self.tokens.drain(..self.position);
            self.position = 0;
        }
        while self.tokens.len() <= self.position + offset {
            if self
                .tokens
                .last()
                .is_some_and(|token| token.kind == TokenKind::Eof)
            {
                let eof = self.tokens.last().expect("checked above").clone();
                self.tokens.push(eof);
                continue;
            }
            let token = self.lexer.next_token()?;
            self.tokens.push(token);
        }
        Ok(())
    }

    #[inline]
    fn peek(&mut self) -> Result<&Token, ScriptError> {
        self.fill(0)?;
        Ok(&self.tokens[self.position])
    }

    fn peek_at(&mut self, offset: usize) -> Result<&Token, ScriptError> {
        self.fill(offset)?;
        Ok(&self.tokens[self.position + offset])
    }

    fn peek_kind(&mut self) -> Result<TokenKind, ScriptError> {
        Ok(self.peek()?.kind.clone())
    }

    fn peek_punct_at(&mut self, offset: usize) -> Result<Option<&'static str>, ScriptError> {
        Ok(match self.peek_at(offset)?.kind {
            TokenKind::Punct(punct) => Some(punct),
            _ => None,
        })
    }

    fn bump(&mut self) -> Result<(), ScriptError> {
        self.fill(0)?;
        self.previous_end = self.tokens[self.position].end;
        self.position += 1;
        Ok(())
    }

    fn advance(&mut self) -> Result<Token, ScriptError> {
        self.fill(0)?;
        let token = self.tokens[self.position].clone();
        self.position += 1;
        self.previous_end = token.end;
        Ok(token)
    }

    fn at_eof(&mut self) -> Result<bool, ScriptError> {
        Ok(self.peek()?.kind == TokenKind::Eof)
    }

    fn offset(&mut self) -> Result<usize, ScriptError> {
        Ok(self.peek()?.start)
    }

    fn error_here(&mut self, message: impl Into<String>) -> ScriptError {
        let offset = self.peek().map(|token| token.start).unwrap_or(0);
        ScriptError {
            offset,
            message: message.into(),
            name: "SyntaxError".to_string(),
        }
    }

    #[inline]
    fn is_punct(&mut self, punct: &str) -> Result<bool, ScriptError> {
        Ok(matches!(self.peek()?.kind, TokenKind::Punct(found) if found == punct))
    }

    #[inline]
    fn eat_punct(&mut self, punct: &str) -> Result<bool, ScriptError> {
        if self.is_punct(punct)? {
            self.bump()?;
            Ok(true)
        } else {
            Ok(false)
        }
    }

    fn expect_punct(&mut self, punct: &str) -> Result<(), ScriptError> {
        if self.is_punct(punct)? {
            self.bump()
        } else {
            let found = self.describe_current()?;
            Err(self.error_here(format!("expected {punct} but found {found}")))
        }
    }

    fn describe_current(&mut self) -> Result<String, ScriptError> {
        Ok(match &self.peek()?.kind {
            TokenKind::Eof => "end of input".to_string(),
            TokenKind::Identifier(name) | TokenKind::EscapedIdentifier(name) => name.to_string(),
            TokenKind::PrivateName(name) => format!("#{name}"),
            TokenKind::Punct(punct) => (*punct).to_string(),
            TokenKind::Number(value) => value.to_string(),
            TokenKind::BigInt(digits) => format!("{digits}n"),
            TokenKind::String(_) => "a string".to_string(),
            TokenKind::Template { .. } => "a template".to_string(),
            TokenKind::Regex { .. } => "a regular expression".to_string(),
        })
    }

    #[inline]
    fn is_word(&mut self, word: &str) -> Result<bool, ScriptError> {
        Ok(matches!(&self.peek()?.kind, TokenKind::Identifier(found) if found == word))
    }

    fn is_word_at(&mut self, offset: usize, word: &str) -> Result<bool, ScriptError> {
        Ok(matches!(&self.peek_at(offset)?.kind, TokenKind::Identifier(found) if found == word))
    }

    #[inline]
    fn eat_word(&mut self, word: &str) -> Result<bool, ScriptError> {
        if self.is_word(word)? {
            self.bump()?;
            Ok(true)
        } else {
            Ok(false)
        }
    }

    fn expect_word(&mut self, word: &str) -> Result<(), ScriptError> {
        if self.eat_word(word)? {
            Ok(())
        } else {
            let found = self.describe_current()?;
            Err(self.error_here(format!("expected {word} but found {found}")))
        }
    }

    fn newline_before_current(&mut self) -> Result<bool, ScriptError> {
        Ok(self.peek()?.newline_before)
    }

    // automatic semicolon insertion: a newline, a closing brace or the end stands in for one
    fn consume_semicolon(&mut self) -> Result<(), ScriptError> {
        if self.eat_punct(";")? {
            return Ok(());
        }
        if self.is_punct("}")? || self.at_eof()? || self.newline_before_current()? {
            return Ok(());
        }
        let found = self.describe_current()?;
        Err(self.error_here(format!("expected ; but found {found}")))
    }

    fn expect_eof(&mut self) -> Result<(), ScriptError> {
        if self.at_eof()? {
            Ok(())
        } else {
            let found = self.describe_current()?;
            Err(self.error_here(format!("unexpected {found}")))
        }
    }

    // ---- names ----

    // keeps in mind that the function being parsed names arguments
    fn note_arguments(&mut self, name: &str) -> Result<(), ScriptError> {
        if name == "arguments" {
            if self.context.disallow_arguments {
                return Err(self.error_here("arguments is not valid here"));
            }
            self.names_arguments = true;
        }
        Ok(())
    }

    fn is_reserved(&self, name: &str) -> bool {
        is_keyword(name) && !(name == "yield" && !self.context.in_generator && !self.context.strict)
            || self.context.strict && is_strict_reserved(name)
            || name == "await"
                && (self.context.in_async || self.context.module || self.context.in_static_block)
    }

    fn is_binding_identifier(&mut self) -> Result<bool, ScriptError> {
        self.fill(0)?;
        Ok(match &self.tokens[self.position].kind {
            TokenKind::Identifier(name) | TokenKind::EscapedIdentifier(name) => {
                !self.is_reserved(name)
            }
            _ => false,
        })
    }

    // a binding identifier in a declared position, which strict mode refuses
    // when it names eval or arguments
    fn parse_declared_identifier(&mut self) -> Result<Name, ScriptError> {
        let name = self.parse_binding_identifier()?;
        if self.context.strict && (&*name == "eval" || &*name == "arguments") {
            return Err(self.error_here(format!("cannot declare {name} in strict mode")));
        }
        Ok(name)
    }

    fn parse_binding_identifier(&mut self) -> Result<Name, ScriptError> {
        self.fill(0)?;
        let found: Option<Name> = match &self.tokens[self.position].kind {
            TokenKind::Identifier(name) | TokenKind::EscapedIdentifier(name)
                if !self.is_reserved(name) =>
            {
                Some(name.clone())
            }
            _ => None,
        };
        if let Some(name) = found {
            self.bump()?;
            Ok(name)
        } else {
            let found = self.describe_current()?;
            Err(self.error_here(format!("expected an identifier but found {found}")))
        }
    }

    // any identifier name, keywords included, as property names allow
    fn parse_identifier_name(&mut self) -> Result<Name, ScriptError> {
        self.fill(0)?;
        let found: Option<Name> = match &self.tokens[self.position].kind {
            TokenKind::Identifier(name) | TokenKind::EscapedIdentifier(name) => Some(name.clone()),
            _ => None,
        };
        if let Some(name) = found {
            self.bump()?;
            Ok(name)
        } else {
            let found = self.describe_current()?;
            Err(self.error_here(format!("expected a property name but found {found}")))
        }
    }

    // ---- statements ----

    fn parse_body_with_directives(
        &mut self,
        until_eof: bool,
    ) -> Result<(Vec<Stmt>, bool, bool), ScriptError> {
        let mut body = Vec::new();
        let mut strict = self.context.strict;
        let mut has_use_strict = false;
        let mut in_prologue = true;
        let mut prologue_strict_error: Option<(usize, &'static str)> = None;
        loop {
            if until_eof && self.at_eof()? || !until_eof && self.is_punct("}")? {
                break;
            }
            if in_prologue {
                if matches!(self.peek()?.kind, TokenKind::String(_)) {
                    let start = self.peek()?.start;
                    let end = self.peek()?.end;
                    let tok_strict_err = self.peek()?.strict_error;
                    let raw = &self.lexer.source()[start..end];
                    let next_ends = matches!(self.peek_punct_at(1)?, Some(";" | "}"))
                        || self.peek_at(1)?.newline_before
                        || self.peek_at(1)?.kind == TokenKind::Eof;
                    if next_ends {
                        if let Some(msg) = tok_strict_err
                            && prologue_strict_error.is_none()
                        {
                            prologue_strict_error = Some((start, msg));
                        }
                        if raw == "'use strict'" || raw == "\"use strict\"" {
                            strict = true;
                            has_use_strict = true;
                            self.context.strict = true;
                            if let Some((offset, msg)) = prologue_strict_error {
                                return Err(ScriptError {
                                    offset,
                                    message: msg.to_string(),
                                    name: "SyntaxError".to_string(),
                                });
                            }
                        }
                    } else {
                        in_prologue = false;
                    }
                } else {
                    in_prologue = false;
                }
            }
            self.parse_list_item(&mut body)?;
        }
        Ok((body, strict, has_use_strict))
    }

    fn parse_list_item(&mut self, body: &mut Vec<Stmt>) -> Result<(), ScriptError> {
        body.push(Stmt::Position(self.offset()?));
        body.push(self.parse_statement_list_item()?);
        Ok(())
    }

    // the spec's declaration early errors: the names a statement list binds
    // before it runs must not collide, so a lexical name is never a duplicate,
    // never a hoisted var, and never a parameter of the function body it opens
    fn check_declarations(
        &mut self,
        bodies: &[&[Stmt]],
        params: Option<(&[Pattern], Option<&Pattern>)>,
        functions_are_var: bool,
        parameters_may_not_repeat: bool,
    ) -> Result<(), ScriptError> {
        // each lexical name, where it was declared, and whether it is a plain
        // function a sloppy block may declare again under annex b
        let mut lexicals: Vec<(Name, usize, bool)> = Vec::new();
        for body in bodies {
            let mut offset = 0;
            for statement in *body {
                match statement {
                    Stmt::Position(at) => offset = *at,
                    Stmt::Declaration { kind, declarators } if *kind != DeclarationKind::Var => {
                        let mut names = Vec::new();
                        for declarator in declarators {
                            bound_names(&declarator.target, &mut names);
                        }
                        lexicals.extend(names.into_iter().map(|name| (name, offset, false)));
                    }
                    Stmt::Class(class) => {
                        if let Some(name) = &class.name {
                            lexicals.push((name.clone(), offset, false));
                        }
                    }
                    // a function declared in a block binds lexically there,
                    // while one in a script or a function body declares a var
                    // hoisted to that scope
                    Stmt::Function(function) if !functions_are_var => {
                        if let Some(name) = &function.name {
                            let plain = !self.context.strict
                                && !function.is_async
                                && !function.is_generator;
                            lexicals.push((name.clone(), offset, plain));
                        }
                    }
                    _ => {}
                }
            }
        }
        // most lists declare nothing lexically, and then nothing below can collide
        if lexicals.is_empty() && !parameters_may_not_repeat {
            return Ok(());
        }
        let mut seen: HashMap<&str, bool> = HashMap::default();
        for (name, offset, plain) in &lexicals {
            match seen.get(&**name) {
                Some(&earlier) if !(earlier && *plain) => {
                    return Err(self.declaration_error(name, *offset));
                }
                Some(_) => {}
                None => {
                    seen.insert(name, *plain);
                }
            }
        }
        let mut vars = Vec::new();
        for body in bodies {
            for statement in *body {
                match statement {
                    Stmt::Function(function) if functions_are_var => {
                        vars.extend(function.name.clone());
                    }
                    _ => collect_var_names_in(statement, &mut vars),
                }
            }
        }
        let vars: HashSet<Name> = vars.into_iter().collect();
        for (name, offset, _) in &lexicals {
            if vars.contains(name) {
                return Err(self.declaration_error(name, *offset));
            }
        }
        if let Some((params, rest)) = params {
            let mut bound = Vec::new();
            for param in params {
                bound_names(param, &mut bound);
            }
            if let Some(rest) = rest {
                bound_names(rest, &mut bound);
            }
            let mut seen_params = HashSet::default();
            for name in &bound {
                if !seen_params.insert(name.clone()) && parameters_may_not_repeat {
                    let offset = self.peek().map(|token| token.start).unwrap_or(0);
                    return Err(self.declaration_error(name, offset));
                }
            }
            for (name, offset, _) in &lexicals {
                if seen_params.contains(name) {
                    return Err(self.declaration_error(name, *offset));
                }
            }
        }
        Ok(())
    }

    fn declaration_error(&self, name: &str, offset: usize) -> ScriptError {
        ScriptError {
            offset,
            message: format!("identifier '{name}' has already been declared"),
            name: "SyntaxError".to_string(),
        }
    }

    fn parse_statement_list_item(&mut self) -> Result<Stmt, ScriptError> {
        if self.is_word("function")? {
            let start = self.offset()?;
            self.bump()?;
            return Ok(Stmt::Function(
                self.parse_function_declaration(start, false)?,
            ));
        }
        if self.is_word("async")?
            && self.is_word_at(1, "function")?
            && !self.peek_at(1)?.newline_before
        {
            let start = self.offset()?;
            self.bump()?;
            self.bump()?;
            return Ok(Stmt::Function(
                self.parse_function_declaration(start, true)?,
            ));
        }
        if self.is_word("class")? || self.is_punct("@")? {
            let class = self.parse_class(true)?;
            return Ok(Stmt::Class(class));
        }
        if let Some(asynchronous) = self.using_declaration(false)? {
            if asynchronous {
                self.bump()?;
            }
            self.bump()?;
            let declarators = self.parse_declarators(DeclarationKind::Const, true)?;
            if declarators
                .iter()
                .any(|declarator| !matches!(declarator.target, Pattern::Identifier(_)))
            {
                return Err(self.error_here("a using declaration binds names, not patterns"));
            }
            self.consume_semicolon()?;
            return Ok(Stmt::Declaration {
                kind: DeclarationKind::Const,
                declarators: using_declarators(declarators, asynchronous),
            });
        }
        if self.is_word("const")? || self.is_let_declaration()? {
            let kind = if self.eat_word("const")? {
                DeclarationKind::Const
            } else {
                self.bump()?;
                DeclarationKind::Let
            };
            let declarators = self.parse_declarators(kind, true)?;
            self.consume_semicolon()?;
            return Ok(Stmt::Declaration { kind, declarators });
        }
        self.parse_statement_in(false, !self.context.strict)
    }

    // Some(true) at "await using" and Some(false) at "using" when a name follows on the same
    // line; a for head does not read "using of" as a declaration
    fn using_declaration(&mut self, for_head: bool) -> Result<Option<bool>, ScriptError> {
        let (asynchronous, at) = if self.is_word("using")? {
            (false, 1)
        } else if self.is_word("await")?
            && self.context.in_async
            && self.is_word_at(1, "using")?
            && !self.peek_at(1)?.newline_before
        {
            (true, 2)
        } else {
            return Ok(None);
        };
        let next = self.peek_at(at)?;
        let binding = !next.newline_before
            && match &next.kind {
                TokenKind::Identifier(name) | TokenKind::EscapedIdentifier(name) => {
                    (!is_keyword(name) || matches!(name.as_str(), "yield" | "await"))
                        && name != "let"
                        && !(for_head
                            && !asynchronous
                            && name == "of"
                            && !matches!(self.peek_at(at + 1)?.kind, TokenKind::Punct("=")))
                }
                _ => false,
            };
        Ok(binding.then_some(asynchronous))
    }

    // "let" starts a declaration when a binding follows it, otherwise it is a name
    fn is_let_declaration(&mut self) -> Result<bool, ScriptError> {
        if !self.is_word("let")? {
            return Ok(false);
        }
        Ok(match self.peek_at(1)?.kind.clone() {
            TokenKind::Punct("[" | "{") => true,
            TokenKind::Identifier(name) | TokenKind::EscapedIdentifier(name) => {
                !(is_keyword(&name) && name != "yield" && name != "let") || name == "await"
            }
            _ => false,
        })
    }

    fn check_lexical_target(&self, target: &Pattern, offset: usize) -> Result<(), ScriptError> {
        let mut names = Vec::new();
        bound_names(target, &mut names);
        for name in names {
            if &*name == "let" {
                return Err(ScriptError {
                    offset,
                    message: "let is disallowed as a lexically bound name".to_string(),
                    name: "SyntaxError".to_string(),
                });
            }
        }
        Ok(())
    }

    fn parse_declarators(
        &mut self,
        kind: DeclarationKind,
        allow_in: bool,
    ) -> Result<Vec<Declarator>, ScriptError> {
        let mut declarators = Vec::new();
        loop {
            let target_start = self.offset()?;
            let target = self.parse_binding_target()?;
            if kind != DeclarationKind::Var {
                self.check_lexical_target(&target, target_start)?;
            }
            let init = if self.eat_punct("=")? {
                Some(self.parse_assignment(allow_in)?)
            } else {
                if kind == DeclarationKind::Const && allow_in {
                    return Err(self.error_here("a const declaration needs an initializer"));
                }
                if !matches!(target, Pattern::Identifier(_)) && allow_in {
                    return Err(self.error_here("a destructuring declaration needs an initializer"));
                }
                None
            };
            declarators.push(Declarator { target, init });
            if !self.eat_punct(",")? {
                return Ok(declarators);
            }
        }
    }

    fn parse_statement(&mut self) -> Result<Stmt, ScriptError> {
        crate::host::between::pause();
        self.parse_body(false)
    }

    // the statement an if or a loop runs, which has a place of its own as one in a block does
    fn parse_body(&mut self, allow_sloppy_function: bool) -> Result<Stmt, ScriptError> {
        let start = self.offset()?;
        let body = self.parse_statement_in(allow_sloppy_function, false)?;
        Ok(match body {
            Stmt::Expression(_) | Stmt::Return(_) | Stmt::Throw(_) => {
                Stmt::Block(vec![Stmt::Position(start), body])
            }
            _ => body,
        })
    }

    fn parse_statement_in(
        &mut self,
        allow_sloppy_function: bool,
        allow_labelled_function: bool,
    ) -> Result<Stmt, ScriptError> {
        self.check_nesting()?;
        self.fill(0)?;
        enum StmtDispatch {
            Block,
            Empty,
            Var,
            If,
            For,
            While,
            Do,
            Switch,
            Break,
            Continue,
            Return,
            Throw,
            Try,
            Debugger,
            With,
            Function,
            Async,
            ForbiddenDecl(&'static str),
            Let,
            MaybeLabel,
            Expr,
        }
        let dispatch = match &self.tokens[self.position].kind {
            TokenKind::Punct("{") => StmtDispatch::Block,
            TokenKind::Punct(";") => StmtDispatch::Empty,
            TokenKind::Identifier(word) => match word.as_str() {
                "var" => StmtDispatch::Var,
                "if" => StmtDispatch::If,
                "for" => StmtDispatch::For,
                "while" => StmtDispatch::While,
                "do" => StmtDispatch::Do,
                "switch" => StmtDispatch::Switch,
                "break" => StmtDispatch::Break,
                "continue" => StmtDispatch::Continue,
                "return" => StmtDispatch::Return,
                "throw" => StmtDispatch::Throw,
                "try" => StmtDispatch::Try,
                "debugger" => StmtDispatch::Debugger,
                "with" => StmtDispatch::With,
                "function" => StmtDispatch::Function,
                "async" => StmtDispatch::Async,
                "class" => StmtDispatch::ForbiddenDecl("class"),
                "const" => StmtDispatch::ForbiddenDecl("const"),
                "let" => StmtDispatch::Let,
                _ => StmtDispatch::MaybeLabel,
            },
            TokenKind::EscapedIdentifier(_) => StmtDispatch::MaybeLabel,
            _ => StmtDispatch::Expr,
        };
        match dispatch {
            StmtDispatch::Block => {
                self.bump()?;
                let body = self.parse_block_body()?;
                Ok(Stmt::Block(body))
            }
            StmtDispatch::Empty => {
                self.bump()?;
                Ok(Stmt::Empty)
            }
            StmtDispatch::Var => {
                self.bump()?;
                let declarators = self.parse_declarators(DeclarationKind::Var, true)?;
                self.consume_semicolon()?;
                Ok(Stmt::Declaration {
                    kind: DeclarationKind::Var,
                    declarators,
                })
            }
            StmtDispatch::If => self.parse_if(),
            StmtDispatch::For => self.parse_for(),
            StmtDispatch::While => self.parse_while_statement(),
            StmtDispatch::Do => self.parse_do_while_statement(),
            StmtDispatch::Switch => self.parse_switch(),
            StmtDispatch::Break | StmtDispatch::Continue => {
                self.parse_break_continue_statement(matches!(dispatch, StmtDispatch::Break))
            }
            StmtDispatch::Return => self.parse_return_statement(),
            StmtDispatch::Throw => self.parse_throw_statement(),
            StmtDispatch::Try => self.parse_try(),
            StmtDispatch::Debugger => {
                self.bump()?;
                self.consume_semicolon()?;
                Ok(Stmt::Debugger)
            }
            StmtDispatch::With => self.parse_with_statement(),
            StmtDispatch::Function => {
                if !allow_sloppy_function
                    || self.context.strict
                    || matches!(self.peek_punct_at(1)?, Some("*"))
                {
                    return Err(self.error_here("a function declaration cannot appear here"));
                }
                let start = self.offset()?;
                self.bump()?;
                Ok(Stmt::Function(
                    self.parse_function_declaration(start, false)?,
                ))
            }
            StmtDispatch::Async
                if self.is_word_at(1, "function")? && !self.peek_at(1)?.newline_before =>
            {
                Err(self.error_here("an async function declaration cannot appear here"))
            }
            StmtDispatch::ForbiddenDecl(word) => {
                Err(self.error_here(format!("a {word} declaration cannot appear here")))
            }
            StmtDispatch::Let
                if matches!(self.peek_punct_at(1)?, Some("["))
                    || (!self.peek_at(1)?.newline_before && self.is_let_declaration()?) =>
            {
                Err(self.error_here("a let declaration cannot appear here"))
            }
            StmtDispatch::Async | StmtDispatch::Let | StmtDispatch::MaybeLabel => {
                self.parse_labeled_or_expr_statement(allow_labelled_function)
            }
            StmtDispatch::Expr => self.parse_expression_statement(),
        }
    }

    #[cfg_attr(debug_assertions, inline(never))]
    fn parse_while_statement(&mut self) -> Result<Stmt, ScriptError> {
        self.bump()?;
        self.expect_punct("(")?;
        let test = self.parse_expression(true)?;
        self.expect_punct(")")?;
        let body = Box::new(self.parse_statement()?);
        Ok(Stmt::While { test, body })
    }

    #[cfg_attr(debug_assertions, inline(never))]
    fn parse_do_while_statement(&mut self) -> Result<Stmt, ScriptError> {
        self.bump()?;
        let body = Box::new(self.parse_statement()?);
        self.expect_word("while")?;
        self.expect_punct("(")?;
        let test = self.parse_expression(true)?;
        self.expect_punct(")")?;
        // the semicolon after do-while is always optional
        self.eat_punct(";")?;
        Ok(Stmt::DoWhile { body, test })
    }

    #[cfg_attr(debug_assertions, inline(never))]
    fn parse_break_continue_statement(&mut self, is_break: bool) -> Result<Stmt, ScriptError> {
        self.bump()?;
        let label = if !self.newline_before_current()? && self.is_binding_identifier()? {
            Some(self.parse_binding_identifier()?)
        } else {
            None
        };
        self.consume_semicolon()?;
        Ok(if is_break {
            Stmt::Break(label)
        } else {
            Stmt::Continue(label)
        })
    }

    #[cfg_attr(debug_assertions, inline(never))]
    fn parse_return_statement(&mut self) -> Result<Stmt, ScriptError> {
        if !self.context.in_function {
            return Err(self.error_here("return is only valid inside a function"));
        }
        self.bump()?;
        let argument = if self.is_punct(";")?
            || self.is_punct("}")?
            || self.at_eof()?
            || self.newline_before_current()?
        {
            None
        } else {
            Some(self.parse_expression(true)?)
        };
        self.consume_semicolon()?;
        Ok(Stmt::Return(argument))
    }

    #[cfg_attr(debug_assertions, inline(never))]
    fn parse_throw_statement(&mut self) -> Result<Stmt, ScriptError> {
        self.bump()?;
        if self.newline_before_current()? {
            return Err(self.error_here("a newline cannot follow throw"));
        }
        let argument = self.parse_expression(true)?;
        self.consume_semicolon()?;
        Ok(Stmt::Throw(argument))
    }

    #[cfg_attr(debug_assertions, inline(never))]
    fn parse_with_statement(&mut self) -> Result<Stmt, ScriptError> {
        if self.context.strict {
            return Err(self.error_here("strict mode code may not contain with statements"));
        }
        self.bump()?;
        self.expect_punct("(")?;
        let object = self.parse_expression(true)?;
        self.expect_punct(")")?;
        let body_start = self.offset()?;
        let async_function = self.is_word("async")?
            && matches!(&self.peek_at(1)?.kind, TokenKind::Identifier(word) if word == "function")
            && !self.peek_at(1)?.newline_before;
        let body = self.parse_statement()?;
        // a declaration cannot be the body of a with statement
        let mut labelled = &body;
        while let Stmt::Labeled { body, .. } = labelled {
            labelled = body;
        }
        let declaration = async_function
            || match labelled {
                Stmt::Function(_) | Stmt::Class(_) => true,
                Stmt::Declaration { kind, .. } => *kind != DeclarationKind::Var,
                _ => false,
            };
        if declaration {
            return Err(ScriptError {
                offset: body_start,
                message: "a declaration cannot be the body of a with statement".to_string(),
                name: "SyntaxError".to_string(),
            });
        }
        Ok(Stmt::With {
            object,
            body: Box::new(body),
        })
    }

    #[cfg_attr(debug_assertions, inline(never))]
    fn parse_labeled_or_expr_statement(
        &mut self,
        allow_labelled_function: bool,
    ) -> Result<Stmt, ScriptError> {
        if matches!(self.peek_punct_at(1)?, Some(":")) {
            let label: Option<Name> = match &self.tokens[self.position].kind {
                TokenKind::Identifier(word) | TokenKind::EscapedIdentifier(word)
                    if !self.is_reserved(word) =>
                {
                    Some(word.as_str().into())
                }
                _ => None,
            };
            if let Some(label) = label {
                if self.labels.contains(&label) {
                    return Err(
                        self.error_here(format!("label '{label}' has already been declared"))
                    );
                }
                self.bump()?;
                self.bump()?;
                self.labels.push(label.clone());
                let body =
                    self.parse_statement_in(allow_labelled_function, allow_labelled_function);
                self.labels.pop();
                return Ok(Stmt::Labeled {
                    label,
                    body: Box::new(body?),
                });
            }
        }
        self.parse_expression_statement()
    }

    fn parse_expression_statement(&mut self) -> Result<Stmt, ScriptError> {
        let expression = self.parse_expression(true)?;
        self.consume_semicolon()?;
        Ok(Stmt::Expression(expression))
    }

    fn parse_block_body(&mut self) -> Result<Vec<Stmt>, ScriptError> {
        let mut body = Vec::new();
        while !self.is_punct("}")? {
            if self.at_eof()? {
                return Err(self.error_here("expected } before the end of input"));
            }
            self.parse_list_item(&mut body)?;
        }
        self.bump()?;
        self.check_declarations(&[body.as_slice()], None, false, false)?;
        Ok(with_using(body))
    }

    fn parse_if(&mut self) -> Result<Stmt, ScriptError> {
        self.bump()?;
        self.expect_punct("(")?;
        let test = self.parse_expression(true)?;
        self.expect_punct(")")?;
        let allow_fun = !self.context.strict;
        let consequent = Box::new(self.parse_body(allow_fun)?);
        let alternate = if self.eat_word("else")? {
            Some(Box::new(self.parse_body(allow_fun)?))
        } else {
            None
        };
        Ok(Stmt::If {
            test,
            consequent,
            alternate,
        })
    }

    fn check_for_lexical(
        &self,
        names: &[Name],
        body: &Stmt,
        offset: usize,
    ) -> Result<(), ScriptError> {
        let mut seen = HashSet::default();
        for name in names {
            if &**name == "let" {
                return Err(ScriptError {
                    offset,
                    message: "let is disallowed as a lexically bound name".to_string(),
                    name: "SyntaxError".to_string(),
                });
            }
            if !seen.insert(name.clone()) {
                return Err(self.declaration_error(name, offset));
            }
        }
        let mut vars = Vec::new();
        collect_var_names_in(body, &mut vars);
        for var in vars {
            if seen.contains(&var) {
                return Err(self.declaration_error(&var, offset));
            }
        }
        Ok(())
    }

    fn parse_for(&mut self) -> Result<Stmt, ScriptError> {
        self.bump()?;
        let is_await = if self.is_word("await")? && self.context.in_async {
            self.bump()?;
            true
        } else {
            false
        };
        self.expect_punct("(")?;
        let mut using = None;
        let init = if self.is_punct(";")? {
            None
        } else if let Some(asynchronous) = self.using_declaration(true)? {
            match self.parse_for_using(asynchronous, is_await)? {
                Ok(stmt) => return Ok(stmt),
                Err(for_init) => {
                    using = Some(asynchronous);
                    Some(for_init)
                }
            }
        } else if self.is_word("var")? || self.is_word("const")? || self.is_let_declaration()? {
            match self.parse_for_declaration(is_await)? {
                Ok(stmt) => return Ok(stmt),
                Err(for_init) => Some(for_init),
            }
        } else {
            match self.parse_for_expression(is_await)? {
                Ok(stmt) => return Ok(stmt),
                Err(for_init) => Some(for_init),
            }
        };
        self.parse_for_rest(init, using)
    }

    #[cfg_attr(debug_assertions, inline(never))]
    fn parse_for_using(
        &mut self,
        asynchronous: bool,
        is_await: bool,
    ) -> Result<Result<Stmt, ForInit>, ScriptError> {
        if asynchronous {
            self.bump()?;
        }
        self.bump()?;
        let target = self.parse_binding_target()?;
        if !matches!(target, Pattern::Identifier(_)) {
            return Err(self.error_here("a using declaration binds names, not patterns"));
        }
        if self.eat_word("of")? {
            let right = self.parse_assignment(true)?;
            self.expect_punct(")")?;
            let body = self.parse_statement()?;
            let declaration = Stmt::Declaration {
                kind: DeclarationKind::Const,
                declarators: using_declarators(
                    vec![Declarator {
                        target,
                        init: Some(Expr::Identifier(USING_VALUE.into())),
                    }],
                    asynchronous,
                ),
            };
            let statements = vec![declaration, body];
            self.check_declarations(&[statements.as_slice()], None, false, false)?;
            return Ok(Ok(Stmt::ForOf {
                left: ForHead::Declaration {
                    kind: DeclarationKind::Const,
                    target: Pattern::Identifier(USING_VALUE.into()),
                },
                right,
                body: Box::new(Stmt::Block(wrap_using(statements, asynchronous))),
                is_await,
            }));
        }
        if self.is_word("in")? {
            return Err(self.error_here("a for-in head cannot declare with using"));
        }
        self.expect_punct("=")?;
        let mut declarators = vec![Declarator {
            target,
            init: Some(self.parse_assignment(false)?),
        }];
        if self.eat_punct(",")? {
            declarators.extend(self.parse_declarators(DeclarationKind::Const, false)?);
        }
        if declarators.iter().any(|declarator| {
            declarator.init.is_none() || !matches!(declarator.target, Pattern::Identifier(_))
        }) {
            return Err(self.error_here("a using declaration needs a name and an initializer"));
        }
        Ok(Err(ForInit::Declaration {
            kind: DeclarationKind::Const,
            declarators: using_declarators(declarators, asynchronous),
        }))
    }

    #[cfg_attr(debug_assertions, inline(never))]
    fn parse_for_declaration(
        &mut self,
        is_await: bool,
    ) -> Result<Result<Stmt, ForInit>, ScriptError> {
        let decl_start = self.offset()?;
        let kind = match self.advance()?.kind {
            TokenKind::Identifier(word) if word == "var" => DeclarationKind::Var,
            TokenKind::Identifier(word) if word == "const" => DeclarationKind::Const,
            _ => DeclarationKind::Let,
        };
        let target = self.parse_binding_target()?;
        if kind != DeclarationKind::Var {
            self.check_lexical_target(&target, decl_start)?;
        }
        if self.is_word("of")? || self.is_word("in")? {
            let left = ForHead::Declaration { kind, target };
            return self.parse_for_in_of(left, is_await, decl_start).map(Ok);
        }
        let mut declarators = vec![Declarator {
            target,
            init: if self.eat_punct("=")? {
                Some(self.parse_assignment(false)?)
            } else {
                if kind == DeclarationKind::Const {
                    return Err(self.error_here("a const declaration needs an initializer"));
                }
                None
            },
        }];
        if self.eat_punct(",")? {
            declarators.extend(self.parse_declarators(kind, false)?);
        }
        Ok(Err(ForInit::Declaration { kind, declarators }))
    }

    #[cfg_attr(debug_assertions, inline(never))]
    fn parse_for_expression(
        &mut self,
        is_await: bool,
    ) -> Result<Result<Stmt, ForInit>, ScriptError> {
        let start = self.offset()?;
        let parenthesized = self.is_punct("(")?;
        let bare_async = !is_await
            && matches!(self.peek_kind()?, TokenKind::Identifier(ref w) if w == "async")
            && self.is_word_at(1, "of")?
            && (self.peek_at(1)?.newline_before
                || !matches!(self.peek_at(2)?.kind, TokenKind::Punct("=>")));
        if bare_async {
            return Err(self.error_here("the left-hand side of a for-of loop may not be 'async'"));
        }
        let expression = self.parse_expression(false)?;
        if self.is_word("of")? || self.is_word("in")? {
            if matches!(expression, Expr::Object(_) | Expr::Array(_)) && parenthesized {
                return Err(ScriptError {
                    offset: start,
                    message: "invalid assignment target".to_string(),
                    name: "SyntaxError".to_string(),
                });
            }
            let target = self.to_pattern(expression, start, false)?;
            return self
                .parse_for_in_of(ForHead::Target(target), is_await, start)
                .map(Ok);
        }
        Ok(Err(ForInit::Expression(expression)))
    }

    #[cfg_attr(debug_assertions, inline(never))]
    fn parse_for_rest(
        &mut self,
        init: Option<ForInit>,
        using: Option<bool>,
    ) -> Result<Stmt, ScriptError> {
        self.expect_punct(";")?;
        let test = if self.is_punct(";")? {
            None
        } else {
            Some(self.parse_expression(true)?)
        };
        self.expect_punct(";")?;
        let update = if self.is_punct(")")? {
            None
        } else {
            Some(self.parse_expression(true)?)
        };
        self.expect_punct(")")?;
        let body_start = self.offset()?;
        let body = Box::new(self.parse_statement()?);
        if let Some(ForInit::Declaration {
            kind,
            ref declarators,
        }) = init
            && kind != DeclarationKind::Var
        {
            let mut names = Vec::new();
            for declarator in declarators {
                bound_names(&declarator.target, &mut names);
            }
            self.check_for_lexical(&names, &body, body_start)?;
        }
        let statement = Stmt::For {
            init,
            test,
            update,
            body,
        };
        Ok(match using {
            Some(asynchronous) => Stmt::Block(wrap_using(vec![statement], asynchronous)),
            None => statement,
        })
    }

    fn parse_for_in_of(
        &mut self,
        left: ForHead,
        is_await: bool,
        head_offset: usize,
    ) -> Result<Stmt, ScriptError> {
        let is_of = self.eat_word("of")?;
        if !is_of {
            self.expect_word("in")?;
        }
        let right = if is_of {
            self.parse_assignment(true)?
        } else {
            self.parse_expression(true)?
        };
        self.expect_punct(")")?;
        let body = Box::new(self.parse_statement()?);
        if let ForHead::Declaration { kind, ref target } = left
            && kind != DeclarationKind::Var
        {
            let mut names = Vec::new();
            bound_names(target, &mut names);
            self.check_for_lexical(&names, &body, head_offset)?;
        }
        if is_of {
            Ok(Stmt::ForOf {
                left,
                right,
                body,
                is_await,
            })
        } else {
            Ok(Stmt::ForIn { left, right, body })
        }
    }

    fn parse_switch(&mut self) -> Result<Stmt, ScriptError> {
        self.bump()?;
        self.expect_punct("(")?;
        let discriminant = self.parse_expression(true)?;
        self.expect_punct(")")?;
        self.expect_punct("{")?;
        let mut cases = Vec::new();
        let mut seen_default = false;
        while !self.eat_punct("}")? {
            let test = if self.eat_word("case")? {
                Some(self.parse_expression(true)?)
            } else if self.eat_word("default")? {
                if seen_default {
                    return Err(self.error_here("a switch has more than one default"));
                }
                seen_default = true;
                None
            } else {
                return Err(self.error_here("expected case or default"));
            };
            self.expect_punct(":")?;
            let mut body = Vec::new();
            while !self.is_word("case")? && !self.is_word("default")? && !self.is_punct("}")? {
                if self.at_eof()? {
                    return Err(self.error_here("unterminated switch"));
                }
                self.parse_list_item(&mut body)?;
            }
            cases.push(SwitchCase { test, body });
        }
        // all clauses of a switch share one scope, so their declarations
        // collide across the cases as one list
        let bodies: Vec<&[Stmt]> = cases.iter().map(|case| case.body.as_slice()).collect();
        self.check_declarations(&bodies, None, false, false)?;
        if bodies.iter().any(|body| using_kind(body).is_some()) {
            return Err(self.error_here("a case clause cannot declare with using"));
        }
        Ok(Stmt::Switch {
            discriminant,
            cases,
        })
    }

    fn parse_try(&mut self) -> Result<Stmt, ScriptError> {
        self.bump()?;
        self.expect_punct("{")?;
        let block = self.parse_block_body()?;
        let handler = if self.eat_word("catch")? {
            let param = if self.eat_punct("(")? {
                let param = self.parse_binding_target()?;
                self.expect_punct(")")?;
                Some(param)
            } else {
                None
            };
            self.expect_punct("{")?;
            let body = self.parse_block_body()?;
            // the catch's bindings are one scope with the block it opens, so
            // its parameters may not repeat and may not collide with the
            // block's lexical declarations
            if let Some(pattern) = &param {
                self.check_declarations(
                    &[body.as_slice()],
                    Some((std::slice::from_ref(pattern), None)),
                    false,
                    true,
                )?;
            }
            Some(CatchClause { param, body })
        } else {
            None
        };
        let finalizer = if self.eat_word("finally")? {
            self.expect_punct("{")?;
            Some(self.parse_block_body()?)
        } else {
            None
        };
        if handler.is_none() && finalizer.is_none() {
            return Err(self.error_here("try needs a catch or finally clause"));
        }
        Ok(Stmt::Try {
            block,
            handler,
            finalizer,
        })
    }

    // ---- patterns ----

    fn parse_binding_target(&mut self) -> Result<Pattern, ScriptError> {
        if self.eat_punct("[")? {
            let mut elements = Vec::new();
            let mut rest = None;
            loop {
                if self.eat_punct("]")? {
                    break;
                }
                if self.eat_punct(",")? {
                    elements.push(None);
                    continue;
                }
                if self.eat_punct("...")? {
                    rest = Some(Box::new(self.parse_binding_target()?));
                    self.expect_punct("]")?;
                    break;
                }
                elements.push(Some(self.parse_binding_element()?));
                if !self.is_punct("]")? {
                    self.expect_punct(",")?;
                }
            }
            return Ok(Pattern::Array { elements, rest });
        }
        if self.eat_punct("{")? {
            let mut properties = Vec::new();
            let mut rest = None;
            while !self.eat_punct("}")? {
                if self.eat_punct("...")? {
                    rest = Some(Box::new(Pattern::Identifier(
                        self.parse_declared_identifier()?,
                    )));
                    self.expect_punct("}")?;
                    break;
                }
                let shorthand = matches!(
                    self.peek_kind()?,
                    TokenKind::Identifier(_) | TokenKind::EscapedIdentifier(_)
                ) && !matches!(self.peek_punct_at(1)?, Some(":"));
                if shorthand {
                    let name = self.parse_declared_identifier()?;
                    let mut value = Pattern::Identifier(name.clone());
                    if self.eat_punct("=")? {
                        value = Pattern::Default {
                            target: Box::new(value),
                            default: Box::new(self.parse_assignment(true)?),
                        };
                    }
                    properties.push((PropertyKey::Static(name), value));
                } else {
                    let key = self.parse_property_key(false)?;
                    self.expect_punct(":")?;
                    properties.push((key, self.parse_binding_element()?));
                }
                if !self.is_punct("}")? {
                    self.expect_punct(",")?;
                }
            }
            return Ok(Pattern::Object { properties, rest });
        }
        Ok(Pattern::Identifier(self.parse_declared_identifier()?))
    }

    fn parse_binding_element(&mut self) -> Result<Pattern, ScriptError> {
        let target = self.parse_binding_target()?;
        if self.eat_punct("=")? {
            Ok(Pattern::Default {
                target: Box::new(target),
                default: Box::new(self.parse_assignment(true)?),
            })
        } else {
            Ok(target)
        }
    }

    // reinterprets an expression as an assignment target, for destructuring assignment
    fn to_pattern(
        &self,
        expression: Expr,
        offset: usize,
        allow_default: bool,
    ) -> Result<Pattern, ScriptError> {
        let invalid = || ScriptError {
            offset,
            message: "invalid assignment target".to_string(),
            name: "SyntaxError".to_string(),
        };
        Ok(match expression {
            Expr::Identifier(name) => {
                if self.context.strict && (&*name == "eval" || &*name == "arguments") {
                    return Err(invalid());
                }
                Pattern::Identifier(name)
            }
            Expr::Member {
                optional: false, ..
            }
            | Expr::Index {
                optional: false, ..
            }
            | Expr::PrivateMember {
                optional: false, ..
            }
            | Expr::SuperMember(_) => Pattern::Expression(Box::new(expression)),
            Expr::Assign {
                operator: AssignOperator::Assign,
                target,
                value,
            } if allow_default => Pattern::Default {
                target,
                default: value,
            },
            Expr::Array(elements) => {
                let mut patterns = Vec::new();
                let mut rest = None;
                let count = elements.len();
                for (index, element) in elements.into_iter().enumerate() {
                    match element {
                        ArrayElement::Hole => patterns.push(None),
                        ArrayElement::Item(item) => {
                            patterns.push(Some(self.to_pattern(item, offset, true)?))
                        }
                        ArrayElement::Spread(item) if index + 1 == count => {
                            rest = Some(Box::new(self.to_pattern(item, offset, false)?));
                        }
                        ArrayElement::Spread(_) => return Err(invalid()),
                    }
                }
                Pattern::Array {
                    elements: patterns,
                    rest,
                }
            }
            Expr::Object(properties) => {
                let mut patterns = Vec::new();
                let mut rest = None;
                let count = properties.len();
                for (index, property) in properties.into_iter().enumerate() {
                    match property {
                        ObjectProperty::Value(key, value) => {
                            patterns.push((key, self.to_pattern(value, offset, true)?));
                        }
                        ObjectProperty::Prototype(value) => {
                            patterns.push((
                                PropertyKey::Static("__proto__".into()),
                                self.to_pattern(value, offset, true)?,
                            ));
                        }
                        ObjectProperty::CoverInit(name, default) => {
                            if self.context.strict && (&*name == "eval" || &*name == "arguments") {
                                return Err(invalid());
                            }
                            patterns.push((
                                PropertyKey::Static(name.clone()),
                                Pattern::Default {
                                    target: Box::new(Pattern::Identifier(name)),
                                    default: Box::new(default),
                                },
                            ));
                        }
                        ObjectProperty::Spread(value) if index + 1 == count => {
                            rest = Some(Box::new(self.to_pattern(value, offset, false)?));
                        }
                        _ => return Err(invalid()),
                    }
                }
                Pattern::Object {
                    properties: patterns,
                    rest,
                }
            }
            _ => return Err(invalid()),
        })
    }

    // ---- expressions ----

    pub(super) fn parse_expression(&mut self, allow_in: bool) -> Result<Expr, ScriptError> {
        let first = self.parse_assignment(allow_in)?;
        if !self.is_punct(",")? {
            return Ok(first);
        }
        let mut expressions = vec![first];
        while self.eat_punct(",")? {
            expressions.push(self.parse_assignment(allow_in)?);
        }
        Ok(Expr::Sequence(expressions))
    }

    // the compiler walks what is nested here too, so half the stack stays for it
    fn check_nesting(&mut self) -> Result<(), ScriptError> {
        if crate::stack::below(2) == Some(true) {
            return Err(ScriptError {
                name: "RangeError".to_string(),
                ..self.error_here("Maximum call stack size exceeded")
            });
        }
        Ok(())
    }

    fn parse_assignment(&mut self, allow_in: bool) -> Result<Expr, ScriptError> {
        self.check_nesting()?;
        if let Some(arrow) = self.try_parse_arrow(allow_in)? {
            return Ok(arrow);
        }
        if self.context.in_generator && self.is_word("yield")? {
            return self.parse_yield(allow_in);
        }
        let start = self.offset()?;
        let parenthesized = self.is_punct("(")?;
        let left = self.parse_conditional(allow_in)?;
        let operator = match &self.peek()?.kind {
            TokenKind::Punct(punct) => assign_operator(punct),
            _ => None,
        };
        let Some(operator) = operator else {
            return Ok(left);
        };
        let target = if operator == AssignOperator::Assign {
            if parenthesized && matches!(left, Expr::Object(_) | Expr::Array(_)) {
                return Err(ScriptError {
                    offset: start,
                    message: "invalid assignment target".to_string(),
                    name: "SyntaxError".to_string(),
                });
            }
            if parenthesized && let Expr::Identifier(ref name) = left {
                if self.context.strict && (&**name == "eval" || &**name == "arguments") {
                    return Err(ScriptError {
                        offset: start,
                        message: "invalid assignment target".to_string(),
                        name: "SyntaxError".to_string(),
                    });
                }
                Pattern::Expression(Box::new(left))
            } else {
                self.to_pattern(left, start, false)?
            }
        } else {
            match left {
                Expr::Identifier(_)
                | Expr::Member {
                    optional: false, ..
                }
                | Expr::Index {
                    optional: false, ..
                }
                | Expr::PrivateMember {
                    optional: false, ..
                }
                | Expr::SuperMember(_) => self.to_pattern(left, start, false)?,
                _ => {
                    return Err(ScriptError {
                        offset: start,
                        message: "invalid compound assignment target".to_string(),
                        name: "SyntaxError".to_string(),
                    });
                }
            }
        };
        self.bump()?;
        let value = self.parse_assignment(allow_in)?;
        Ok(Expr::Assign {
            operator,
            target: Box::new(target),
            value: Box::new(value),
        })
    }

    fn parse_yield(&mut self, allow_in: bool) -> Result<Expr, ScriptError> {
        if self.context.in_class_field {
            return Err(self.error_here("yield is not valid in a class field"));
        }
        if self.context.disallow_yield_expr {
            return Err(self.error_here("yield expression is not valid in formal parameters"));
        }
        self.bump()?;
        if self.newline_before_current()? {
            return Ok(Expr::Yield {
                argument: None,
                delegate: false,
            });
        }
        let delegate = self.eat_punct("*")?;
        let ends = matches!(
            self.peek_kind()?,
            TokenKind::Punct(")" | "]" | "}" | "," | ";" | ":") | TokenKind::Eof
        ) || self.is_word("in")?;
        let argument = if ends && !delegate {
            None
        } else {
            Some(Box::new(self.parse_assignment(allow_in)?))
        };
        Ok(Expr::Yield { argument, delegate })
    }

    // tries the arrow parameter grammar and rewinds when no arrow follows
    fn try_parse_arrow(&mut self, allow_in: bool) -> Result<Option<Expr>, ScriptError> {
        let (start, starts_async, starts_paren, starts_ident) = {
            let tok = self.peek()?;
            match &tok.kind {
                TokenKind::Punct("(") => (tok.start, false, true, false),
                TokenKind::Identifier(word) => (tok.start, word == "async", false, true),
                TokenKind::EscapedIdentifier(_) => (tok.start, false, false, true),
                _ => return Ok(None),
            }
        };
        let mut is_async = false;
        let mut lookahead = 0;
        let mut head_is_paren = starts_paren;
        let mut head_is_ident = starts_ident;
        if starts_async {
            let next = self.peek_at(1)?;
            if !next.newline_before {
                match &next.kind {
                    TokenKind::Punct("(") => {
                        is_async = true;
                        lookahead = 1;
                        head_is_paren = true;
                        head_is_ident = false;
                    }
                    TokenKind::Identifier(_) | TokenKind::EscapedIdentifier(_) => {
                        is_async = true;
                        lookahead = 1;
                        head_is_paren = false;
                        head_is_ident = true;
                    }
                    _ => {}
                }
            }
        }
        // a single identifier parameter: x => ...
        if head_is_ident {
            let after = self.peek_at(lookahead + 1)?;
            if matches!(after.kind, TokenKind::Punct("=>")) && !after.newline_before {
                let valid = match &self.tokens[self.position + lookahead].kind {
                    TokenKind::Identifier(name) | TokenKind::EscapedIdentifier(name) => {
                        !self.is_reserved(name) && !(is_async && name == "await")
                    }
                    _ => false,
                };
                if valid {
                    if is_async {
                        self.bump()?;
                    }
                    let saved_async = self.context.in_async;
                    if is_async {
                        self.context.in_async = true;
                    }
                    let name = self.parse_declared_identifier();
                    self.context.in_async = saved_async;
                    let name = name?;
                    self.bump()?;
                    let outer_eval = self.eval_context.take();
                    return Ok(Some(self.parse_arrow_body(
                        start,
                        vec![Pattern::Identifier(name)],
                        None,
                        is_async,
                        allow_in,
                        outer_eval,
                    )?));
                }
            }
            return Ok(None);
        }
        if !head_is_paren {
            return Ok(None);
        }
        // reject non-parameter (...) without scanning past tokens that need contextual lexing
        let mut scan = lookahead + 1;
        loop {
            match &self.peek_at(scan)?.kind {
                TokenKind::Punct(")") => {
                    let after = self.peek_at(scan + 1)?;
                    if !matches!(after.kind, TokenKind::Punct("=>")) || after.newline_before {
                        return Ok(None);
                    }
                    break;
                }
                TokenKind::Identifier(_) | TokenKind::EscapedIdentifier(_) => {
                    match &self.peek_at(scan + 1)?.kind {
                        TokenKind::Punct(",") => scan += 2,
                        TokenKind::Punct(")") => scan += 1,
                        TokenKind::Punct("=") => break,
                        _ => return Ok(None),
                    }
                }
                TokenKind::Punct("..." | "{" | "[") => break,
                _ => return Ok(None),
            }
        }
        self.fill(0)?;
        let saved_position = self.position;
        let saved_head = self.tokens[saved_position].clone();
        let arrow_key = (
            saved_head.start,
            is_async,
            self.context.in_generator,
            self.context.in_async,
        );
        if self.failed_arrows.contains(&arrow_key) {
            return Ok(None);
        }
        let saved_previous_end = self.previous_end;
        let saved_context = self.context;
        let saved_rescans = self.rescan_count;
        let saved_needs_object_validation = self.needs_object_validation;
        // an eval called in the parameters belongs to the arrow they turn out to open
        let outer_eval = self.eval_context.take();
        let outer_arguments = self.names_arguments;
        self.held += 1;
        if is_async {
            self.bump()?;
            self.context.in_async = true;
        }
        self.context.disallow_yield_expr = self.context.in_generator;
        self.context.disallow_await_expr = self.context.in_async;
        let attempt = self.parse_formal_parameters();
        let arrow_follows = match &attempt {
            Ok(_) => self.is_punct("=>")? && !self.newline_before_current()?,
            Err(_) => false,
        };
        self.context = saved_context;
        self.held -= 1;
        if !arrow_follows {
            self.failed_arrows.insert(arrow_key);
            if self.rescan_count != saved_rescans {
                self.tokens.truncate(saved_position);
                self.tokens.push(saved_head.clone());
                self.lexer.set_position(saved_head.end);
            }
            self.position = saved_position;
            self.previous_end = saved_previous_end;
            self.eval_context = outer_eval;
            self.names_arguments = outer_arguments;
            self.needs_object_validation = saved_needs_object_validation;
            return Ok(None);
        }
        let (params, rest) = attempt.expect("checked above");
        self.bump()?;
        Ok(Some(self.parse_arrow_body(
            start, params, rest, is_async, allow_in, outer_eval,
        )?))
    }

    fn parse_arrow_body(
        &mut self,
        start: usize,
        params: Vec<Pattern>,
        rest: Option<Pattern>,
        is_async: bool,
        allow_in: bool,
        outer_eval: Option<EvalContext>,
    ) -> Result<Expr, ScriptError> {
        let saved = self.context;
        let saved_labels = std::mem::take(&mut self.labels);
        self.context.in_async = is_async;
        self.context.in_static_block = false;
        self.context.in_class_field = false;
        self.context.in_generator = false;
        self.context.disallow_yield_expr = false;
        self.context.disallow_await_expr = false;
        self.context.in_function = true;
        let body = if self.eat_punct("{")? {
            let (body, strict, has_use_strict) = self.parse_body_with_directives(false)?;
            self.expect_punct("}")?;
            self.check_function_params(None, &params, &rest, has_use_strict)?;
            self.check_declarations(
                &[body.as_slice()],
                Some((params.as_slice(), rest.as_ref())),
                true,
                true,
            )?;
            self.context.strict = strict;
            with_using(body)
        } else {
            self.check_declarations(&[], Some((params.as_slice(), rest.as_ref())), true, true)?;
            vec![
                Stmt::Position(self.offset()?),
                Stmt::Return(Some(self.parse_assignment(allow_in)?)),
            ]
        };
        let strict = self.context.strict;
        self.context = saved;
        self.labels = saved_labels;
        let eval_context = std::mem::replace(&mut self.eval_context, outer_eval);
        Ok(Expr::Function(Rc::new(FunctionNode {
            name: None,
            params,
            rest,
            body,
            kind: FunctionKind::Arrow,
            is_async,
            is_generator: false,
            strict,
            source: (start, self.previous_end),
            eval_context,
            names_arguments: self.names_arguments,
        })))
    }

    fn parse_formal_parameters(&mut self) -> Result<(Vec<Pattern>, Option<Pattern>), ScriptError> {
        self.expect_punct("(")?;
        let mut params = Vec::new();
        let mut rest = None;
        while !self.eat_punct(")")? {
            if self.eat_punct("...")? {
                rest = Some(self.parse_binding_target()?);
                self.expect_punct(")")?;
                break;
            }
            params.push(self.parse_binding_element()?);
            if !self.is_punct(")")? {
                self.expect_punct(",")?;
            }
        }
        Ok((params, rest))
    }

    fn parse_conditional(&mut self, allow_in: bool) -> Result<Expr, ScriptError> {
        let test = self.parse_binary(Precedence::Lowest, allow_in)?;
        if !self.eat_punct("?")? {
            return Ok(test);
        }
        let consequent = self.parse_assignment(true)?;
        self.expect_punct(":")?;
        let alternate = self.parse_assignment(allow_in)?;
        Ok(Expr::Conditional {
            test: Box::new(test),
            consequent: Box::new(consequent),
            alternate: Box::new(alternate),
        })
    }

    fn parse_binary(&mut self, minimum: Precedence, allow_in: bool) -> Result<Expr, ScriptError> {
        let private_name = match &self.peek()?.kind {
            TokenKind::PrivateName(name) => Some(name.clone()),
            _ => None,
        };
        let mut left = if let Some(name) = private_name {
            if !allow_in || minimum.rank() >= Precedence::Relational.rank() {
                return Err(self.error_here("unexpected private identifier"));
            }
            // "#field in object" checks for a private name
            self.bump()?;
            self.expect_word("in")?;
            let object = self.parse_binary(Precedence::Relational, allow_in)?;
            Expr::PrivateIn {
                name,
                object: Box::new(object),
            }
        } else {
            self.parse_unary()?
        };
        let mut has_and_or = false;
        let mut has_coalesce = false;
        loop {
            let Some((precedence, operator)) = binary_operator(&self.peek()?.kind, allow_in) else {
                return Ok(left);
            };
            if precedence.rank() <= minimum.rank() {
                // exponentiation is the one right-associative binary operator
                if !(precedence == Precedence::Exponent && minimum == Precedence::Exponent) {
                    return Ok(left);
                }
            }
            if (precedence == Precedence::Coalesce && has_and_or)
                || (matches!(precedence, Precedence::LogicalOr | Precedence::LogicalAnd)
                    && (has_coalesce || minimum == Precedence::Coalesce))
            {
                return Err(self.error_here("cannot mix ?? with && or || without parentheses"));
            }
            if precedence == Precedence::Coalesce {
                has_coalesce = true;
            } else if matches!(precedence, Precedence::LogicalOr | Precedence::LogicalAnd) {
                has_and_or = true;
            }
            self.bump()?;
            let next_minimum = if precedence == Precedence::Exponent {
                Precedence::Multiplicative
            } else {
                precedence
            };
            let right = self.parse_binary(next_minimum, allow_in)?;
            left = match operator {
                BinaryKind::Binary(operator) => Expr::Binary {
                    operator,
                    left: Box::new(left),
                    right: Box::new(right),
                },
                BinaryKind::Logical(operator) => Expr::Logical {
                    operator,
                    left: Box::new(left),
                    right: Box::new(right),
                },
            };
        }
    }

    fn parse_unary(&mut self) -> Result<Expr, ScriptError> {
        self.check_nesting()?;
        enum UnaryHead {
            Op(UnaryOperator),
            Await,
            Update(bool),
            None,
        }
        let allow_await = self.context.in_async;
        let (start, head) = {
            let tok = self.peek()?;
            let head = match &tok.kind {
                TokenKind::Punct("!") => UnaryHead::Op(UnaryOperator::Not),
                TokenKind::Punct("-") => UnaryHead::Op(UnaryOperator::Negative),
                TokenKind::Punct("+") => UnaryHead::Op(UnaryOperator::Positive),
                TokenKind::Punct("~") => UnaryHead::Op(UnaryOperator::BitNot),
                TokenKind::Punct("++") => UnaryHead::Update(true),
                TokenKind::Punct("--") => UnaryHead::Update(false),
                TokenKind::Identifier(word) if word == "typeof" => {
                    UnaryHead::Op(UnaryOperator::TypeOf)
                }
                TokenKind::Identifier(word) if word == "void" => UnaryHead::Op(UnaryOperator::Void),
                TokenKind::Identifier(word) if word == "delete" => {
                    UnaryHead::Op(UnaryOperator::Delete)
                }
                TokenKind::Identifier(word) if word == "await" && allow_await => UnaryHead::Await,
                _ => UnaryHead::None,
            };
            (tok.start, head)
        };
        let operator = match head {
            UnaryHead::Op(operator) => Some(operator),
            UnaryHead::Await => {
                if self.context.in_class_field {
                    return Err(self.error_here("await is not valid in a class field"));
                }
                if self.context.disallow_await_expr {
                    return Err(
                        self.error_here("await expression is not valid in formal parameters")
                    );
                }
                self.bump()?;
                let argument = self.parse_unary()?;
                return Ok(Expr::Await(Box::new(argument)));
            }
            UnaryHead::Update(increment) => {
                self.bump()?;
                let target = self.parse_unary()?;
                let target = self.check_update_target(target, start)?;
                return Ok(Expr::Update {
                    increment,
                    prefix: true,
                    target: Box::new(target),
                });
            }
            UnaryHead::None => None,
        };
        let Some(operator) = operator else {
            return self.parse_postfix();
        };
        self.bump()?;
        let argument = self.parse_unary()?;
        if operator == UnaryOperator::Delete
            && self.context.strict
            && matches!(argument, Expr::Identifier(_))
        {
            return Err(ScriptError {
                offset: start,
                message: "delete of an unqualified name in strict mode".to_string(),
                name: "SyntaxError".to_string(),
            });
        }
        if self.is_punct("**")? {
            return Err(self.error_here("a unary expression cannot be the base of **"));
        }
        Ok(Expr::Unary {
            operator,
            argument: Box::new(argument),
        })
    }

    fn check_update_target(&self, target: Expr, offset: usize) -> Result<Expr, ScriptError> {
        match target {
            Expr::Identifier(ref name) => {
                if self.context.strict && (&**name == "eval" || &**name == "arguments") {
                    return Err(ScriptError {
                        offset,
                        message: "invalid update target in strict mode".to_string(),
                        name: "SyntaxError".to_string(),
                    });
                }
                Ok(target)
            }
            Expr::Member {
                optional: false, ..
            }
            | Expr::Index {
                optional: false, ..
            }
            | Expr::PrivateMember {
                optional: false, ..
            }
            | Expr::SuperMember(_) => Ok(target),
            _ => Err(ScriptError {
                offset,
                message: "invalid update target".to_string(),
                name: "SyntaxError".to_string(),
            }),
        }
    }

    fn parse_postfix(&mut self) -> Result<Expr, ScriptError> {
        let start = self.offset()?;
        let expression = self.parse_left_hand_side()?;
        let post_inc = {
            let tok = self.peek()?;
            if !tok.newline_before {
                match tok.kind {
                    TokenKind::Punct("++") => Some(true),
                    TokenKind::Punct("--") => Some(false),
                    _ => None,
                }
            } else {
                None
            }
        };
        if let Some(increment) = post_inc {
            self.bump()?;
            let target = self.check_update_target(expression, start)?;
            return Ok(Expr::Update {
                increment,
                prefix: false,
                target: Box::new(target),
            });
        }
        Ok(expression)
    }

    fn parse_arguments(&mut self) -> Result<Vec<Argument>, ScriptError> {
        self.expect_punct("(")?;
        let mut arguments = Vec::new();
        while !self.eat_punct(")")? {
            if self.eat_punct("...")? {
                arguments.push(Argument::Spread(self.parse_assignment(true)?));
            } else {
                arguments.push(Argument::Value(self.parse_assignment(true)?));
            }
            if !self.is_punct(")")? {
                self.expect_punct(",")?;
            }
        }
        Ok(arguments)
    }

    fn parse_left_hand_side(&mut self) -> Result<Expr, ScriptError> {
        enum LhsHead {
            New,
            Super,
            Import,
            Primary,
        }
        let (start, head) = {
            let tok = self.peek()?;
            let head = match &tok.kind {
                TokenKind::Identifier(w) if w == "new" => LhsHead::New,
                TokenKind::Identifier(w) if w == "super" => LhsHead::Super,
                TokenKind::Identifier(w) if w == "import" => LhsHead::Import,
                _ => LhsHead::Primary,
            };
            (tok.start, head)
        };
        let mut expression = match head {
            LhsHead::New => self.parse_new()?,
            LhsHead::Super => self.parse_super()?,
            LhsHead::Import => self.parse_import_expression()?,
            LhsHead::Primary => self.parse_primary()?,
        };
        let mut in_chain = false;
        enum Tail {
            Dot,
            OptDot,
            Bracket,
            Paren,
            Template,
            End,
        }
        loop {
            let tail = match &self.peek()?.kind {
                TokenKind::Punct(".") => Tail::Dot,
                TokenKind::Punct("?.") => Tail::OptDot,
                TokenKind::Punct("[") => Tail::Bracket,
                TokenKind::Punct("(") => Tail::Paren,
                TokenKind::Template { .. } => Tail::Template,
                _ => Tail::End,
            };
            match tail {
                Tail::Dot => {
                    self.bump()?;
                    expression = self.parse_member_name(expression, false)?;
                }
                Tail::OptDot => {
                    self.bump()?;
                    in_chain = true;
                    let opt = match &self.peek()?.kind {
                        TokenKind::Punct("(") => 0u8,
                        TokenKind::Punct("[") => 1u8,
                        TokenKind::Template { .. } => 2u8,
                        _ => 3u8,
                    };
                    expression = match opt {
                        0 => Expr::Call {
                            callee: Box::new(expression),
                            arguments: self.parse_arguments()?,
                            optional: true,
                        },
                        1 => {
                            self.bump()?;
                            let index = self.parse_expression(true)?;
                            self.expect_punct("]")?;
                            Expr::Index {
                                object: Box::new(expression),
                                index: Box::new(index),
                                optional: true,
                            }
                        }
                        2 => {
                            return Err(self.error_here("an optional chain cannot be tagged"));
                        }
                        _ => self.parse_member_name(expression, true)?,
                    };
                }
                Tail::Bracket => {
                    self.bump()?;
                    let index = self.parse_expression(true)?;
                    self.expect_punct("]")?;
                    expression = Expr::Index {
                        object: Box::new(expression),
                        index: Box::new(index),
                        optional: false,
                    };
                }
                Tail::Paren => {
                    if matches!(&expression, Expr::Identifier(name) if &**name == "eval") {
                        let context = EvalContext {
                            new_target: self.context.allow_new_target,
                            super_member: self.context.allow_super_member,
                            super_call: self.context.allow_super_call,
                            class_field: self.context.in_class_field,
                        };
                        self.eval_context.get_or_insert(context);
                        // whose source may name arguments of the function around an arrow
                        self.names_arguments = true;
                    }
                    expression = Expr::Call {
                        callee: Box::new(expression),
                        arguments: self.parse_arguments()?,
                        optional: false,
                    };
                }
                Tail::Template => {
                    if in_chain {
                        return Err(self.error_here("an optional chain cannot be tagged"));
                    }
                    expression = self.parse_tagged_template(expression)?;
                }
                Tail::End => break,
            }
        }
        let _ = start;
        if in_chain {
            expression = Expr::OptionalChain(Box::new(expression));
        }
        Ok(expression)
    }

    fn parse_member_name(&mut self, object: Expr, optional: bool) -> Result<Expr, ScriptError> {
        if let TokenKind::PrivateName(name) = self.peek_kind()? {
            self.bump()?;
            return Ok(Expr::PrivateMember {
                object: Box::new(object),
                name,
                optional,
            });
        }
        let property = self.parse_identifier_name()?;
        Ok(Expr::Member {
            object: Box::new(object),
            property,
            optional,
        })
    }

    fn parse_new(&mut self) -> Result<Expr, ScriptError> {
        self.bump()?;
        if self.eat_punct(".")? {
            self.expect_word("target")?;
            if !self.context.allow_new_target {
                return Err(self.error_here("new.target is only valid inside a function"));
            }
            return Ok(Expr::NewTarget);
        }
        // the callee is a member expression: calls belong to the new, not the callee
        let mut callee = if self.is_word("new")? {
            self.parse_new()?
        } else if self.is_word("super")? {
            self.parse_super()?
        } else if self.is_word("import")? {
            if self.peek_punct_at(1)? == Some(".") && self.is_word_at(2, "meta")? {
                self.bump()?;
                self.bump()?;
                self.bump()?;
                if !self.context.module {
                    return Err(self.error_here("import.meta is only valid in a module"));
                }
                Expr::ImportMeta
            } else {
                return Err(self.error_here("import cannot be constructed"));
            }
        } else {
            self.parse_primary()?
        };
        loop {
            match self.peek_kind()? {
                TokenKind::Punct(".") => {
                    self.bump()?;
                    callee = self.parse_member_name(callee, false)?;
                }
                TokenKind::Punct("[") => {
                    self.bump()?;
                    let index = self.parse_expression(true)?;
                    self.expect_punct("]")?;
                    callee = Expr::Index {
                        object: Box::new(callee),
                        index: Box::new(index),
                        optional: false,
                    };
                }
                TokenKind::Template { .. } => callee = self.parse_tagged_template(callee)?,
                TokenKind::Punct("?.") => {
                    return Err(self.error_here("an optional chain cannot follow new"));
                }
                _ => break,
            }
        }
        let arguments = if self.is_punct("(")? {
            self.parse_arguments()?
        } else {
            Vec::new()
        };
        Ok(Expr::New {
            callee: Box::new(callee),
            arguments,
        })
    }

    fn parse_super(&mut self) -> Result<Expr, ScriptError> {
        self.bump()?;
        match self.peek_kind()? {
            TokenKind::Punct("(") => {
                if !self.context.allow_super_call {
                    return Err(self.error_here("super() is only valid in a derived constructor"));
                }
                Ok(Expr::SuperCall(self.parse_arguments()?))
            }
            TokenKind::Punct(".") => {
                if !self.context.allow_super_member {
                    return Err(self.error_here("super is only valid inside a method"));
                }
                self.bump()?;
                Ok(Expr::SuperMember(PropertyKey::Static(
                    self.parse_identifier_name()?,
                )))
            }
            TokenKind::Punct("[") => {
                if !self.context.allow_super_member {
                    return Err(self.error_here("super is only valid inside a method"));
                }
                self.bump()?;
                let index = self.parse_expression(true)?;
                self.expect_punct("]")?;
                Ok(Expr::SuperMember(PropertyKey::Computed(Box::new(index))))
            }
            _ => Err(self.error_here("super must be called or followed by a property")),
        }
    }

    fn parse_import_expression(&mut self) -> Result<Expr, ScriptError> {
        self.bump()?;
        let mut phase = DynamicImportPhase::Evaluation;
        if self.eat_punct(".")? {
            if self.is_word("meta")? {
                self.bump()?;
                if !self.context.module {
                    return Err(self.error_here("import.meta is only valid in a module"));
                }
                return Ok(Expr::ImportMeta);
            }
            if self.is_word("source")? {
                self.bump()?;
                phase = DynamicImportPhase::Source;
            } else if self.is_word("defer")? {
                self.bump()?;
                phase = DynamicImportPhase::Defer;
            } else {
                return Err(self.error_here("expected meta, source, or defer after import."));
            }
        }
        self.expect_punct("(")?;
        let specifier = Box::new(self.parse_assignment(true)?);
        let options = if self.eat_punct(",")? && !self.is_punct(")")? {
            let options = self.parse_assignment(true)?;
            self.eat_punct(",")?;
            Some(Box::new(options))
        } else {
            None
        };
        self.expect_punct(")")?;
        Ok(Expr::DynamicImport {
            specifier,
            options,
            phase,
        })
    }

    fn parse_tagged_template(&mut self, tag: Expr) -> Result<Expr, ScriptError> {
        let (cooked, raw, expressions) = self.parse_template_parts()?;
        Ok(Expr::TaggedTemplate {
            tag: Box::new(tag),
            cooked,
            raw,
            expressions,
        })
    }

    #[allow(clippy::type_complexity)]
    fn parse_template_parts(
        &mut self,
    ) -> Result<(Vec<Option<Name>>, Vec<Name>, Vec<Expr>), ScriptError> {
        let mut cooked = Vec::new();
        let mut raw = Vec::new();
        let mut expressions = Vec::new();
        let mut token = self.advance()?;
        loop {
            let TokenKind::Template {
                cooked: text,
                raw: raw_text,
                tail,
            } = token.kind
            else {
                return Err(ScriptError {
                    offset: token.start,
                    message: "expected a template".to_string(),
                    name: "SyntaxError".to_string(),
                });
            };
            cooked.push(text);
            raw.push(raw_text.into());
            if tail {
                return Ok((cooked, raw, expressions));
            }
            expressions.push(self.parse_expression(true)?);
            if !self.is_punct("}")? {
                return Err(self.error_here("expected } to close a template substitution"));
            }
            // the brace continues the template, so it is rescanned as template text
            let start = self.peek()?.start;
            self.rescan_count += 1;
            self.tokens.truncate(self.position);
            token = self.lexer.rescan_template_continuation(start)?;
            self.previous_end = token.end;
        }
    }

    fn parse_primary(&mut self) -> Result<Expr, ScriptError> {
        self.fill(0)?;
        let token = &self.tokens[self.position];
        let token_start = token.start;
        let token_newline = token.newline_before;
        if self.context.strict
            && let Some(message) = token.strict_error
        {
            return Err(ScriptError {
                offset: token_start,
                message: message.to_string(),
                name: "SyntaxError".to_string(),
            });
        }
        enum PrimaryHead {
            Done(Expr),
            Template,
            RegexRescan,
            Paren,
            Array,
            Object,
            Class,
            Function,
            AsyncCheck,
            Unexpected,
        }
        let head = match &token.kind {
            TokenKind::Number(value) => PrimaryHead::Done(Expr::Number(*value)),
            TokenKind::BigInt(digits) => PrimaryHead::Done(Expr::BigInt(digits.clone())),
            TokenKind::String(value) => PrimaryHead::Done(Expr::String(value.clone())),
            TokenKind::Template { .. } => PrimaryHead::Template,
            // a rewound arrow attempt can leave the rescanned literal in the buffer
            TokenKind::Regex { pattern, flags } => {
                let pattern = pattern.clone();
                let flags = flags.clone();
                self.bump()?;
                super::pattern::validate_js(&pattern, &flags)
                    .map_err(|message| self.error_here(message))?;
                return Ok(Expr::Regex {
                    pattern,
                    flags: flags.into(),
                });
            }
            TokenKind::Punct("/" | "/=") => PrimaryHead::RegexRescan,
            TokenKind::Punct("(") => PrimaryHead::Paren,
            TokenKind::Punct("[") => PrimaryHead::Array,
            TokenKind::Punct("{") => PrimaryHead::Object,
            TokenKind::Punct("@") => PrimaryHead::Class,
            TokenKind::Identifier(word) => match word.as_str() {
                "this" => PrimaryHead::Done(Expr::This),
                "null" => PrimaryHead::Done(Expr::Null),
                "true" => PrimaryHead::Done(Expr::Bool(true)),
                "false" => PrimaryHead::Done(Expr::Bool(false)),
                "function" => PrimaryHead::Function,
                "async" => PrimaryHead::AsyncCheck,
                "class" => PrimaryHead::Class,
                word if self.is_reserved(word) => {
                    let message = format!("unexpected keyword {word}");
                    return Err(self.error_here(message));
                }
                _ => {
                    let name = word.clone();
                    self.note_arguments(&name)?;
                    PrimaryHead::Done(Expr::Identifier(name))
                }
            },
            TokenKind::EscapedIdentifier(word) => {
                if self.is_reserved(word) {
                    let message = format!("unexpected escaped keyword {word}");
                    return Err(self.error_here(message));
                }
                let name = word.clone();
                self.note_arguments(&name)?;
                PrimaryHead::Done(Expr::Identifier(name))
            }
            _ => PrimaryHead::Unexpected,
        };
        match head {
            PrimaryHead::Done(expr) => {
                self.bump()?;
                Ok(expr)
            }
            PrimaryHead::Template => {
                let (cooked, _, expressions) = self.parse_template_parts()?;
                let quasis = cooked
                    .into_iter()
                    .map(|text| {
                        text.ok_or_else(|| ScriptError {
                            offset: token_start,
                            message: "invalid escape in template".to_string(),
                            name: "SyntaxError".to_string(),
                        })
                    })
                    .collect::<Result<Vec<_>, _>>()?;
                Ok(Expr::Template {
                    quasis,
                    expressions,
                })
            }
            PrimaryHead::RegexRescan => {
                self.rescan_count += 1;
                self.tokens.truncate(self.position);
                let regex = self.lexer.rescan_regex(token_start)?;
                self.tokens.push(Token {
                    newline_before: token_newline,
                    ..regex
                });
                let TokenKind::Regex { pattern, flags } = self.advance()?.kind else {
                    unreachable!("the rescan returns a regular expression");
                };
                super::pattern::validate_js(&pattern, &flags)
                    .map_err(|message| self.error_here(message))?;
                Ok(Expr::Regex {
                    pattern,
                    flags: flags.into(),
                })
            }
            PrimaryHead::Paren => {
                self.bump()?;
                let expression = self.parse_expression(true)?;
                self.expect_punct(")")?;
                Ok(expression)
            }
            PrimaryHead::Array => self.parse_array_literal(),
            PrimaryHead::Object => self.parse_object_literal(),
            PrimaryHead::Class => Ok(Expr::Class(self.parse_class(false)?)),
            PrimaryHead::Function => {
                self.bump()?;
                self.parse_function_expression(token_start, false)
            }
            PrimaryHead::AsyncCheck => {
                if self.is_word_at(1, "function")? && !self.peek_at(1)?.newline_before {
                    self.bump()?;
                    self.bump()?;
                    self.parse_function_expression(token_start, true)
                } else {
                    self.bump()?;
                    Ok(Expr::Identifier("async".into()))
                }
            }
            PrimaryHead::Unexpected => {
                let found = self.describe_current()?;
                Err(self.error_here(format!("unexpected {found}")))
            }
        }
    }

    fn parse_array_literal(&mut self) -> Result<Expr, ScriptError> {
        self.bump()?;
        let mut elements = Vec::new();
        loop {
            if self.eat_punct("]")? {
                return Ok(Expr::Array(elements));
            }
            if self.eat_punct(",")? {
                elements.push(ArrayElement::Hole);
                continue;
            }
            if self.eat_punct("...")? {
                elements.push(ArrayElement::Spread(self.parse_assignment(true)?));
            } else {
                elements.push(ArrayElement::Item(self.parse_assignment(true)?));
            }
            if !self.is_punct("]")? {
                self.expect_punct(",")?;
            }
        }
    }

    fn parse_property_key(&mut self, allow_private: bool) -> Result<PropertyKey, ScriptError> {
        self.fill(0)?;
        let token = &self.tokens[self.position];
        if self.context.strict
            && let Some(message) = token.strict_error
        {
            return Err(ScriptError {
                offset: token.start,
                message: message.to_string(),
                name: "SyntaxError".to_string(),
            });
        }
        enum KeyHead {
            Done(PropertyKey),
            Computed,
            Unexpected,
        }
        let head = match &token.kind {
            TokenKind::Identifier(name) | TokenKind::EscapedIdentifier(name) => {
                KeyHead::Done(PropertyKey::Static(name.as_str().into()))
            }
            TokenKind::String(value) => KeyHead::Done(PropertyKey::Static(value.clone())),
            TokenKind::Number(value) => KeyHead::Done(PropertyKey::Static(number_key(*value))),
            TokenKind::BigInt(digits) => KeyHead::Done(PropertyKey::Static(digits.clone())),
            TokenKind::PrivateName(name) if allow_private => {
                KeyHead::Done(PropertyKey::Private(name.as_str().into()))
            }
            TokenKind::Punct("[") => KeyHead::Computed,
            _ => KeyHead::Unexpected,
        };
        match head {
            KeyHead::Done(key) => {
                self.bump()?;
                Ok(key)
            }
            KeyHead::Computed => {
                self.bump()?;
                let key = self.parse_assignment(true)?;
                self.expect_punct("]")?;
                Ok(PropertyKey::Computed(Box::new(key)))
            }
            KeyHead::Unexpected => {
                let found = self.describe_current()?;
                Err(self.error_here(format!("expected a property name but found {found}")))
            }
        }
    }

    // get, set, async and * prefixes, unless the word itself is the property name
    fn parse_method_prefix(&mut self) -> Result<(bool, bool, Option<MethodKind>), ScriptError> {
        let ends_name = |kind: &TokenKind| {
            matches!(
                kind,
                TokenKind::Punct("(" | ":" | "," | "}" | "=" | ";") | TokenKind::Eof
            )
        };
        let mut is_async = false;
        let mut accessor = None;
        if self.is_word("async")?
            && !ends_name(&self.peek_at(1)?.kind.clone())
            && !self.peek_at(1)?.newline_before
        {
            self.bump()?;
            is_async = true;
        } else if (self.is_word("get")? || self.is_word("set")?)
            && !ends_name(&self.peek_at(1)?.kind.clone())
        {
            let word = self.advance()?;
            accessor = Some(
                if matches!(word.kind, TokenKind::Identifier(ref name) if name == "get") {
                    MethodKind::Getter
                } else {
                    MethodKind::Setter
                },
            );
        }
        let is_generator = accessor.is_none() && self.eat_punct("*")?;
        Ok((is_async, is_generator, accessor))
    }

    fn parse_object_literal(&mut self) -> Result<Expr, ScriptError> {
        self.bump()?;
        let mut properties = Vec::new();
        let mut saw_proto = false;
        while !self.eat_punct("}")? {
            if self.eat_punct("...")? {
                properties.push(ObjectProperty::Spread(self.parse_assignment(true)?));
            } else {
                let start = self.offset()?;
                let (is_async, is_generator, accessor) = self.parse_method_prefix()?;
                let shorthand_name = match self.peek_kind()? {
                    TokenKind::Identifier(name) | TokenKind::EscapedIdentifier(name)
                        if !is_async
                            && !is_generator
                            && accessor.is_none()
                            && !self.is_reserved(&name) =>
                    {
                        Some(name)
                    }
                    _ => None,
                };
                if let Some(name) = shorthand_name
                    && matches!(self.peek_punct_at(1)?, Some("," | "}" | "="))
                {
                    self.note_arguments(&name)?;
                    self.bump()?;
                    if self.eat_punct("=")? {
                        let default = self.parse_assignment(true)?;
                        self.needs_object_validation = true;
                        properties.push(ObjectProperty::CoverInit(name, default));
                    } else {
                        properties.push(ObjectProperty::Value(
                            PropertyKey::Static(name.clone()),
                            Expr::Identifier(name),
                        ));
                    }
                } else {
                    let key = self.parse_property_key(false)?;
                    if is_async || is_generator || accessor.is_some() || self.is_punct("(")? {
                        let kind = match accessor {
                            Some(MethodKind::Getter) => FunctionKind::Getter,
                            Some(MethodKind::Setter) => FunctionKind::Setter,
                            _ => FunctionKind::Method,
                        };
                        let function =
                            self.parse_method(start, &key, kind, is_async, is_generator, false)?;
                        properties.push(ObjectProperty::Method {
                            key,
                            kind: accessor.unwrap_or(MethodKind::Method),
                            function,
                        });
                    } else {
                        self.expect_punct(":")?;
                        let value = self.parse_assignment(true)?;
                        if matches!(&key, PropertyKey::Static(name) if &**name == "__proto__") {
                            if saw_proto {
                                self.needs_object_validation = true;
                            }
                            saw_proto = true;
                            properties.push(ObjectProperty::Prototype(value));
                        } else {
                            properties.push(ObjectProperty::Value(key, value));
                        }
                    }
                }
            }
            if !self.is_punct("}")? {
                self.expect_punct(",")?;
            }
        }
        Ok(Expr::Object(properties))
    }

    // ---- functions and classes ----

    fn check_function_params(
        &mut self,
        name: Option<&Name>,
        params: &[Pattern],
        rest: &Option<Pattern>,
        has_use_strict: bool,
    ) -> Result<(), ScriptError> {
        if !has_use_strict {
            return Ok(());
        }
        if !is_simple_parameter_list(params, rest) {
            return Err(self.error_here(
                "illegal 'use strict' directive in function with non-simple parameter list",
            ));
        }
        let invalid_strict = |ident: &str| {
            ident == "eval" || ident == "arguments" || ident == "yield" || is_strict_reserved(ident)
        };
        if let Some(name) = name
            && invalid_strict(name)
        {
            return Err(self.error_here(format!("cannot name function {name} in strict mode")));
        }
        let mut bound = Vec::new();
        for param in params {
            bound_names(param, &mut bound);
        }
        if let Some(rest) = rest {
            bound_names(rest, &mut bound);
        }
        for ident in bound {
            if invalid_strict(&ident) {
                return Err(self.error_here(format!("cannot declare {ident} in strict mode")));
            }
        }
        Ok(())
    }

    fn key_name(key: &PropertyKey) -> Option<Name> {
        match key {
            PropertyKey::Static(name) => Some(name.clone()),
            PropertyKey::Private(name) => Some(format!("#{name}").into()),
            PropertyKey::Computed(_) => None,
        }
    }

    #[allow(clippy::too_many_arguments)]
    fn parse_function_rest(
        &mut self,
        start: usize,
        name: Option<Name>,
        kind: FunctionKind,
        is_async: bool,
        is_generator: bool,
        super_call: bool,
    ) -> Result<Rc<FunctionNode>, ScriptError> {
        let saved = self.context;
        let saved_labels = std::mem::take(&mut self.labels);
        let outer_eval = self.eval_context.take();
        let outer_arguments = std::mem::take(&mut self.names_arguments);
        self.context.in_async = is_async;
        self.context.in_static_block = false;
        self.context.in_generator = is_generator;
        self.context.disallow_yield_expr = is_generator;
        self.context.disallow_await_expr = is_async;
        self.context.in_function = true;
        self.context.allow_new_target = true;
        self.context.in_class_field = false;
        self.context.disallow_arguments = false;
        if kind != FunctionKind::Normal {
            self.context.allow_super_member = true;
        } else {
            self.context.allow_super_member = false;
            self.context.allow_super_call = false;
        }
        self.context.allow_super_call = super_call;
        let (params, rest) = self.parse_formal_parameters()?;
        self.context.disallow_yield_expr = false;
        self.context.disallow_await_expr = false;
        self.expect_punct("{")?;
        let (body, strict, has_use_strict) = self.parse_body_with_directives(false)?;
        self.expect_punct("}")?;
        self.check_function_params(name.as_ref(), &params, &rest, has_use_strict)?;
        let no_dups =
            strict || !is_simple_parameter_list(&params, &rest) || kind != FunctionKind::Normal;
        self.check_declarations(
            &[body.as_slice()],
            Some((params.as_slice(), rest.as_ref())),
            true,
            no_dups,
        )?;
        let body = with_using(body);
        self.context = saved;
        self.labels = saved_labels;
        let eval_context = std::mem::replace(&mut self.eval_context, outer_eval);
        let names_arguments = std::mem::replace(&mut self.names_arguments, outer_arguments);
        Ok(Rc::new(FunctionNode {
            name,
            params,
            rest,
            body,
            kind,
            is_async,
            is_generator,
            strict,
            source: (start, self.previous_end),
            eval_context,
            names_arguments,
        }))
    }

    fn parse_function_declaration(
        &mut self,
        start: usize,
        is_async: bool,
    ) -> Result<Rc<FunctionNode>, ScriptError> {
        let is_generator = self.eat_punct("*")?;
        let name = self.parse_declared_identifier()?;
        self.parse_function_rest(
            start,
            Some(name),
            FunctionKind::Normal,
            is_async,
            is_generator,
            false,
        )
    }

    fn parse_function_expression(
        &mut self,
        start: usize,
        is_async: bool,
    ) -> Result<Expr, ScriptError> {
        let is_generator = self.eat_punct("*")?;
        let name = if self.is_punct("(")? {
            None
        } else {
            // the name of a generator or async expression follows that function's rules
            let saved = self.context;
            self.context.in_generator = is_generator;
            self.context.in_async = is_async;
            self.context.in_static_block = false;
            let name = self.parse_declared_identifier();
            self.context = saved;
            Some(name?)
        };
        Ok(Expr::Function(self.parse_function_rest(
            start,
            name,
            FunctionKind::Normal,
            is_async,
            is_generator,
            false,
        )?))
    }

    fn parse_method(
        &mut self,
        start: usize,
        key: &PropertyKey,
        kind: FunctionKind,
        is_async: bool,
        is_generator: bool,
        super_call: bool,
    ) -> Result<Rc<FunctionNode>, ScriptError> {
        let name = Self::key_name(key).map(|name| match kind {
            FunctionKind::Getter => format!("get {name}").into(),
            FunctionKind::Setter => format!("set {name}").into(),
            _ => name,
        });
        let function =
            self.parse_function_rest(start, name, kind, is_async, is_generator, super_call)?;
        match kind {
            FunctionKind::Getter if !function.params.is_empty() || function.rest.is_some() => {
                Err(self.error_here("a getter takes no parameters"))
            }
            FunctionKind::Setter if function.params.len() != 1 || function.rest.is_some() => {
                Err(self.error_here("a setter takes exactly one parameter"))
            }
            _ => Ok(function),
        }
    }

    fn parse_decorators(&mut self) -> Result<Vec<Expr>, ScriptError> {
        let mut decorators = Vec::new();
        while self.eat_punct("@")? {
            decorators.push(self.parse_decorator()?);
        }
        Ok(decorators)
    }

    fn parse_decorator(&mut self) -> Result<Expr, ScriptError> {
        if self.eat_punct("(")? {
            let expr = self.parse_expression(true)?;
            self.expect_punct(")")?;
            return Ok(expr);
        }
        let name = self.parse_binding_identifier()?;
        let mut expr = Expr::Identifier(name);
        while self.eat_punct(".")? {
            match self.peek_kind()? {
                TokenKind::PrivateName(name) => {
                    self.bump()?;
                    expr = Expr::PrivateMember {
                        object: Box::new(expr),
                        name,
                        optional: false,
                    };
                }
                _ => {
                    let name = self.parse_identifier_name()?;
                    expr = Expr::Member {
                        object: Box::new(expr),
                        property: name,
                        optional: false,
                    };
                }
            }
        }
        if self.is_punct("(")? {
            let arguments = self.parse_arguments()?;
            expr = Expr::Call {
                callee: Box::new(expr),
                arguments,
                optional: false,
            };
        }
        Ok(expr)
    }

    fn parse_class(&mut self, declaration: bool) -> Result<Rc<ClassNode>, ScriptError> {
        let start = self.offset()?;
        let decorators = self.parse_decorators()?;
        self.expect_word("class")?;
        let saved = self.context;
        self.context.strict = true;
        let name = if self.is_binding_identifier()? {
            Some(self.parse_declared_identifier()?)
        } else if declaration {
            return Err(self.error_here("a class declaration needs a name"));
        } else {
            None
        };
        let superclass = if self.eat_word("extends")? {
            Some(self.parse_left_hand_side()?)
        } else {
            None
        };
        self.expect_punct("{")?;
        let mut constructor = None;
        let mut members = Vec::new();
        while !self.eat_punct("}")? {
            if self.eat_punct(";")? {
                continue;
            }
            let member_start = self.offset()?;
            let member_decorators = self.parse_decorators()?;
            let is_static = self.is_word("static")?
                && !matches!(self.peek_punct_at(1)?, Some("(" | "=" | ";" | "}"))
                && !self.peek_at(1)?.newline_before
                || self.is_word("static")? && matches!(self.peek_punct_at(1)?, Some("{"));
            if is_static {
                self.bump()?;
                if self.is_punct("{")? {
                    if !member_decorators.is_empty() {
                        return Err(self.error_here("decorators are not valid on static blocks"));
                    }
                    let block = self.parse_class_body_function(member_start, true)?;
                    members.push(ClassMember {
                        key: PropertyKey::Static("static".into()),
                        is_static: true,
                        kind: ClassMemberKind::StaticBlock,
                        function: Some(block),
                        decorators: Vec::new(),
                    });
                    continue;
                }
            }
            let method_start = self.offset()?;
            let (is_async, is_generator, accessor) = self.parse_method_prefix()?;
            let key = self.parse_property_key(true)?;
            if self.is_punct("(")? {
                let is_constructor = !is_static
                    && matches!(&key, PropertyKey::Static(name) if &**name == "constructor");
                if is_constructor {
                    if !member_decorators.is_empty()
                        || is_async
                        || is_generator
                        || accessor.is_some()
                        || constructor.is_some()
                    {
                        return Err(self.error_here("invalid class constructor"));
                    }
                    let kind = if superclass.is_some() {
                        FunctionKind::DerivedConstructor
                    } else {
                        FunctionKind::ClassConstructor
                    };
                    let mut function = self.parse_method(
                        method_start,
                        &key,
                        kind,
                        false,
                        false,
                        superclass.is_some(),
                    )?;
                    if let Some(name) = &name {
                        Rc::make_mut(&mut function).name = Some(name.clone());
                    }
                    constructor = Some(function);
                    continue;
                }
                let kind = match accessor {
                    Some(MethodKind::Getter) => FunctionKind::Getter,
                    Some(MethodKind::Setter) => FunctionKind::Setter,
                    _ => FunctionKind::Method,
                };
                let function =
                    self.parse_method(method_start, &key, kind, is_async, is_generator, false)?;
                members.push(ClassMember {
                    key,
                    is_static,
                    kind: match accessor {
                        Some(MethodKind::Getter) => ClassMemberKind::Getter,
                        Some(MethodKind::Setter) => ClassMemberKind::Setter,
                        _ => ClassMemberKind::Method,
                    },
                    function: Some(function),
                    decorators: member_decorators,
                });
                continue;
            }
            if is_async || is_generator || accessor.is_some() {
                return Err(self.error_here("expected a method body"));
            }
            // a field, whose initializer runs as a method on the instance or the class
            let function = if self.eat_punct("=")? {
                let saved_field = self.context;
                let saved_labels = std::mem::take(&mut self.labels);
                let outer_eval = self.eval_context.take();
                self.context.in_class_field = true;
                self.context.disallow_arguments = true;
                self.context.in_function = true;
                self.context.allow_new_target = true;
                self.context.allow_super_member = true;
                self.context.allow_super_call = false;
                self.context.in_async = false;
                self.context.in_static_block = false;
                self.context.in_generator = false;
                let value_start = self.offset()?;
                let value = self.parse_assignment(true)?;
                self.context = saved_field;
                self.labels = saved_labels;
                let eval_context = std::mem::replace(&mut self.eval_context, outer_eval);
                Some(Rc::new(FunctionNode {
                    name: Self::key_name(&key),
                    params: Vec::new(),
                    rest: None,
                    body: vec![Stmt::Position(value_start), Stmt::Return(Some(value))],
                    kind: FunctionKind::Method,
                    is_async: false,
                    is_generator: false,
                    strict: true,
                    source: (value_start, self.previous_end),
                    eval_context,
                    names_arguments: false,
                }))
            } else {
                None
            };
            self.consume_semicolon()?;
            members.push(ClassMember {
                key,
                is_static,
                kind: ClassMemberKind::Field,
                function,
                decorators: member_decorators,
            });
        }
        self.check_private_members(&members, start)?;
        self.context = saved;
        let source = (start, self.previous_end);
        if let Some(ref mut ctor) = constructor {
            Rc::make_mut(ctor).source = source;
        }
        Ok(Rc::new(ClassNode {
            name,
            superclass,
            constructor,
            members,
            decorators,
            source,
        }))
    }

    fn check_private_members(
        &self,
        members: &[ClassMember],
        offset: usize,
    ) -> Result<(), ScriptError> {
        // track (is_static, bitmask: 1=getter, 2=setter, 4=other)
        let mut seen: HashMap<&str, (bool, u8)> = HashMap::default();
        for member in members {
            let PropertyKey::Private(name) = &member.key else {
                continue;
            };
            if &**name == "constructor" {
                return Err(ScriptError {
                    offset,
                    message: "class may not have private field named #constructor".to_string(),
                    name: "SyntaxError".to_string(),
                });
            }
            let bit = match member.kind {
                ClassMemberKind::Getter => 1u8,
                ClassMemberKind::Setter => 2u8,
                _ => 4u8,
            };
            if let Some((prev_static, prev_bits)) = seen.get_mut(&**name) {
                if *prev_static != member.is_static
                    || (*prev_bits & bit) != 0
                    || (*prev_bits | bit) >= 4
                {
                    return Err(ScriptError {
                        offset,
                        message: format!("identifier '#{name}' has already been declared"),
                        name: "SyntaxError".to_string(),
                    });
                }
                *prev_bits |= bit;
            } else {
                seen.insert(name, (member.is_static, bit));
            }
        }
        Ok(())
    }

    fn parse_class_body_function(
        &mut self,
        start: usize,
        _is_static: bool,
    ) -> Result<Rc<FunctionNode>, ScriptError> {
        let saved = self.context;
        let saved_labels = std::mem::take(&mut self.labels);
        let outer_eval = self.eval_context.take();
        self.context.in_function = false;
        self.context.allow_new_target = true;
        self.context.in_async = false;
        self.context.in_generator = false;
        self.context.allow_super_member = true;
        self.context.allow_super_call = false;
        self.context.in_class_field = true;
        self.context.disallow_arguments = true;
        self.context.in_static_block = true;
        self.expect_punct("{")?;
        let body = self.parse_block_body()?;
        self.context = saved;
        self.labels = saved_labels;
        let eval_context = std::mem::replace(&mut self.eval_context, outer_eval);
        Ok(Rc::new(FunctionNode {
            name: Some("static".into()),
            params: Vec::new(),
            rest: None,
            body,
            kind: FunctionKind::Method,
            is_async: false,
            is_generator: false,
            strict: true,
            source: (start, self.previous_end),
            eval_context,
            names_arguments: false,
        }))
    }

    // ---- modules ----

    fn parse_module_export_name(&mut self) -> Result<(Name, bool), ScriptError> {
        if let TokenKind::String(_) = self.peek_kind()? {
            let token = self.advance()?;
            let raw = &self.lexer.source()[token.start..token.end];
            if has_unpaired_surrogate_escape(raw) {
                return Err(ScriptError {
                    offset: token.start,
                    message: "module export name must be well-formed Unicode".to_string(),
                    name: "SyntaxError".to_string(),
                });
            }
            let TokenKind::String(value) = token.kind else {
                unreachable!()
            };
            return Ok((value, true));
        }
        Ok((self.parse_identifier_name()?, false))
    }

    fn parse_import_attributes(&mut self) -> Result<ImportKind, ScriptError> {
        let mut kind = ImportKind::Script;
        if !self.is_word("with")? || self.newline_before_current()? {
            return Ok(kind);
        }
        self.bump()?;
        self.expect_punct("{")?;
        let mut seen: Vec<String> = Vec::new();
        while !self.eat_punct("}")? {
            let key = match self.peek_kind()? {
                TokenKind::String(value) => {
                    let key = value.to_string();
                    self.bump()?;
                    key
                }
                _ => self.parse_identifier_name()?.to_string(),
            };
            if seen.iter().any(|existing| existing == &key) {
                return Err(self.error_here(format!("duplicate import attribute '{key}'")));
            }
            seen.push(key.clone());
            self.expect_punct(":")?;
            let value = match self.advance()?.kind {
                TokenKind::String(value) => value,
                _ => return Err(self.error_here("import attribute value must be a string")),
            };
            if key == "type" {
                kind = match value.as_str() {
                    "json" => ImportKind::Json,
                    "text" => ImportKind::Text,
                    "bytes" => ImportKind::Bytes,
                    _ => ImportKind::Unsupported(value),
                };
            }
            if !self.is_punct("}")? {
                self.expect_punct(",")?;
            }
        }
        Ok(kind)
    }

    fn parse_module_specifier(&mut self) -> Result<(Name, ImportKind), ScriptError> {
        match self.advance()?.kind {
            TokenKind::String(value) => {
                let kind = self.parse_import_attributes()?;
                Ok((value, kind))
            }
            _ => Err(self.error_here("expected a module specifier string")),
        }
    }

    fn parse_import(&mut self) -> Result<ImportDeclaration, ScriptError> {
        self.bump()?;
        if let TokenKind::String(_) = self.peek_kind()? {
            let (specifier, kind) = self.parse_module_specifier()?;
            self.consume_semicolon()?;
            return Ok(ImportDeclaration {
                specifier,
                bindings: Vec::new(),
                kind,
                deferred: false,
            });
        }
        let mut bindings = Vec::new();
        let mut deferred = false;
        if self.is_word("defer")?
            && self.peek_punct_at(1)? == Some("*")
            && !self.peek_at(1)?.newline_before
        {
            self.bump()?;
            deferred = true;
        } else if self.is_binding_identifier()? {
            let local = self.parse_declared_identifier()?;
            if &*local == "source" && self.is_binding_identifier()? {
                if self.is_word("from")? {
                    self.bump()?;
                    if let TokenKind::String(_) = self.peek_kind()? {
                        bindings.push(ImportBinding::Named {
                            imported: "default".into(),
                            local,
                        });
                        let (specifier, kind) = self.parse_module_specifier()?;
                        self.consume_semicolon()?;
                        return Ok(ImportDeclaration {
                            specifier,
                            bindings,
                            kind,
                            deferred: false,
                        });
                    }
                    bindings.push(ImportBinding::Source("from".into()));
                    self.expect_word("from")?;
                    let (specifier, kind) = self.parse_module_specifier()?;
                    self.consume_semicolon()?;
                    return Ok(ImportDeclaration {
                        specifier,
                        bindings,
                        kind,
                        deferred: false,
                    });
                }
                let source_local = self.parse_declared_identifier()?;
                bindings.push(ImportBinding::Source(source_local));
                self.expect_word("from")?;
                let (specifier, kind) = self.parse_module_specifier()?;
                self.consume_semicolon()?;
                return Ok(ImportDeclaration {
                    specifier,
                    bindings,
                    kind,
                    deferred: false,
                });
            }
            bindings.push(ImportBinding::Named {
                imported: "default".into(),
                local,
            });
            if !self.eat_punct(",")? {
                self.expect_word("from")?;
                let (specifier, kind) = self.parse_module_specifier()?;
                self.consume_semicolon()?;
                return Ok(ImportDeclaration {
                    specifier,
                    bindings,
                    kind,
                    deferred: false,
                });
            }
        }
        if self.eat_punct("*")? {
            self.expect_word("as")?;
            bindings.push(ImportBinding::Namespace(self.parse_declared_identifier()?));
        } else {
            self.expect_punct("{")?;
            while !self.eat_punct("}")? {
                let (imported, is_string) = self.parse_module_export_name()?;
                let local = if self.eat_word("as")? {
                    self.parse_declared_identifier()?
                } else {
                    if is_string
                        || self.is_reserved(&imported)
                        || &*imported == "eval"
                        || &*imported == "arguments"
                    {
                        return Err(
                            self.error_here(format!("invalid imported binding name '{imported}'"))
                        );
                    }
                    imported.clone()
                };
                bindings.push(ImportBinding::Named { imported, local });
                if !self.is_punct("}")? {
                    self.expect_punct(",")?;
                }
            }
        }
        self.expect_word("from")?;
        let (specifier, kind) = self.parse_module_specifier()?;
        self.consume_semicolon()?;
        Ok(ImportDeclaration {
            specifier,
            bindings,
            kind,
            deferred,
        })
    }

    fn parse_export(&mut self) -> Result<Vec<ModuleItem>, ScriptError> {
        if self.eat_punct("*")? {
            let alias = if self.eat_word("as")? {
                Some(self.parse_module_export_name()?.0)
            } else {
                None
            };
            self.expect_word("from")?;
            let (from, kind) = self.parse_module_specifier()?;
            self.consume_semicolon()?;
            return Ok(vec![ModuleItem::Export(ExportDeclaration::All {
                from,
                alias,
                kind,
            })]);
        }
        if self.eat_word("default")? {
            return self.parse_export_default();
        }
        if self.eat_punct("{")? {
            return self.parse_export_named();
        }
        let statement = if self.is_word("var")? {
            self.parse_statement()?
        } else {
            self.parse_statement_list_item()?
        };
        if !matches!(
            statement,
            Stmt::Declaration { .. } | Stmt::Function(_) | Stmt::Class(_)
        ) || using_kind(std::slice::from_ref(&statement)).is_some()
        {
            return Err(self.error_here("expected a declaration after export"));
        }
        Ok(vec![ModuleItem::Export(ExportDeclaration::Declaration(
            statement,
        ))])
    }

    #[cfg_attr(debug_assertions, inline(never))]
    fn parse_export_default(&mut self) -> Result<Vec<ModuleItem>, ScriptError> {
        let local: Name = "*default*".into();
        let start = self.offset()?;
        let statement = if self.is_word("function")? {
            self.bump()?;
            self.parse_default_function(start, false)?
        } else if self.is_word("async")?
            && self.is_word_at(1, "function")?
            && !self.peek_at(1)?.newline_before
        {
            self.bump()?;
            self.bump()?;
            self.parse_default_function(start, true)?
        } else if self.is_word("class")? || self.is_punct("@")? {
            let mut class = self.parse_class(false)?;
            if class.name.is_none() {
                Rc::make_mut(&mut class).name = Some("default".into());
            }
            Stmt::Class(class)
        } else {
            let value = self.parse_assignment(true)?;
            self.consume_semicolon()?;
            Stmt::Declaration {
                kind: DeclarationKind::Const,
                declarators: vec![Declarator {
                    target: Pattern::Identifier(local.clone()),
                    init: Some(value),
                }],
            }
        };
        let local = match &statement {
            Stmt::Function(function) => function.name.clone().unwrap_or(local),
            Stmt::Class(class) => class.name.clone().unwrap_or(local),
            _ => local,
        };
        Ok(vec![ModuleItem::Export(ExportDeclaration::Default {
            local,
            statement,
        })])
    }

    #[cfg_attr(debug_assertions, inline(never))]
    fn parse_export_named(&mut self) -> Result<Vec<ModuleItem>, ScriptError> {
        let mut bindings = Vec::new();
        let mut string_locals = false;
        let mut reserved_locals = false;
        while !self.eat_punct("}")? {
            let (local, local_is_string) = self.parse_module_export_name()?;
            if local_is_string {
                string_locals = true;
            } else if self.is_reserved(&local) {
                reserved_locals = true;
            }
            let exported = if self.eat_word("as")? {
                self.parse_module_export_name()?.0
            } else {
                local.clone()
            };
            bindings.push((local, exported));
            if !self.is_punct("}")? {
                self.expect_punct(",")?;
            }
        }
        let (from, kind) = if self.eat_word("from")? {
            let (specifier, kind) = self.parse_module_specifier()?;
            (Some(specifier), kind)
        } else {
            if string_locals || reserved_locals {
                return Err(self.error_here("local export specifier must be an identifier"));
            }
            (None, ImportKind::Script)
        };
        self.consume_semicolon()?;
        Ok(vec![ModuleItem::Export(ExportDeclaration::Named {
            bindings,
            from,
            kind,
        })])
    }

    fn parse_default_function(
        &mut self,
        start: usize,
        is_async: bool,
    ) -> Result<Stmt, ScriptError> {
        let is_generator = self.eat_punct("*")?;
        let name = if self.is_binding_identifier()? {
            self.parse_declared_identifier()?
        } else {
            "default".into()
        };
        Ok(Stmt::Function(self.parse_function_rest(
            start,
            Some(name),
            FunctionKind::Normal,
            is_async,
            is_generator,
            false,
        )?))
    }
}

fn is_simple_parameter_list(params: &[Pattern], rest: &Option<Pattern>) -> bool {
    rest.is_none()
        && params
            .iter()
            .all(|param| matches!(param, Pattern::Identifier(_)))
}

fn syntax_error(message: &str) -> ScriptError {
    ScriptError {
        offset: 0,
        message: message.to_string(),
        name: "SyntaxError".to_string(),
    }
}

fn has_unpaired_surrogate_escape(raw: &str) -> bool {
    let bytes = raw.as_bytes();
    if bytes.len() < 2 {
        return false;
    }
    let inner = &raw[1..raw.len() - 1];
    let mut units: Vec<u16> = Vec::new();
    let mut chars = inner.char_indices().peekable();
    while let Some((_, ch)) = chars.next() {
        if ch != '\\' {
            let mut buf = [0u16; 2];
            units.extend_from_slice(ch.encode_utf16(&mut buf));
            continue;
        }
        let Some((_, esc)) = chars.next() else {
            break;
        };
        match esc {
            'u' => {
                if let Some(&(_, '{')) = chars.peek() {
                    chars.next();
                    let mut val = 0u32;
                    while let Some(&(_, c)) = chars.peek() {
                        chars.next();
                        if c == '}' {
                            break;
                        }
                        if let Some(d) = c.to_digit(16) {
                            val = val.saturating_mul(16).saturating_add(d);
                        }
                    }
                    if val <= 0xFFFF {
                        units.push(val as u16);
                    } else if let Some(cp) = char::from_u32(val) {
                        let mut buf = [0u16; 2];
                        units.extend_from_slice(cp.encode_utf16(&mut buf));
                    }
                } else {
                    let mut val = 0u16;
                    for _ in 0..4 {
                        if let Some((_, c)) = chars.next()
                            && let Some(d) = c.to_digit(16)
                        {
                            val = val * 16 + d as u16;
                        }
                    }
                    units.push(val);
                }
            }
            'x' => {
                let mut val = 0u16;
                for _ in 0..2 {
                    if let Some((_, c)) = chars.next()
                        && let Some(d) = c.to_digit(16)
                    {
                        val = val * 16 + d as u16;
                    }
                }
                units.push(val);
            }
            _ => units.push(esc as u16),
        }
    }
    let mut i = 0;
    while i < units.len() {
        let u = units[i];
        if (0xD800..=0xDBFF).contains(&u) {
            if i + 1 < units.len() && (0xDC00..=0xDFFF).contains(&units[i + 1]) {
                i += 2;
                continue;
            }
            return true;
        }
        if (0xDC00..=0xDFFF).contains(&u) {
            return true;
        }
        i += 1;
    }
    false
}

fn validate_module(items: &[ModuleItem], validate_objects: bool) -> Result<(), ScriptError> {
    let mut lex_names: Vec<Name> = Vec::new();
    let mut var_names: Vec<Name> = Vec::new();
    let mut exported_names: Vec<Name> = Vec::new();
    let mut local_exports: Vec<Name> = Vec::new();

    let push_lex = |lex: &mut Vec<Name>, name: Name| -> Result<(), ScriptError> {
        if lex.contains(&name) {
            return Err(syntax_error(&format!(
                "identifier '{name}' has already been declared"
            )));
        }
        lex.push(name);
        Ok(())
    };
    let push_export = |exported: &mut Vec<Name>, name: Name| -> Result<(), ScriptError> {
        if exported.contains(&name) {
            return Err(syntax_error(&format!("duplicate export '{name}'")));
        }
        exported.push(name);
        Ok(())
    };

    for item in items {
        match item {
            ModuleItem::Import(import) => {
                for binding in &import.bindings {
                    let local = match binding {
                        ImportBinding::Named { local, .. }
                        | ImportBinding::Namespace(local)
                        | ImportBinding::Source(local) => local.clone(),
                    };
                    push_lex(&mut lex_names, local)?;
                }
            }
            ModuleItem::Statement(stmt) => {
                if validate_objects {
                    validate_statement(stmt)?;
                }
                match stmt {
                    Stmt::Declaration {
                        kind: DeclarationKind::Let | DeclarationKind::Const,
                        declarators,
                    } => {
                        let mut names = Vec::new();
                        for d in declarators {
                            bound_names(&d.target, &mut names);
                        }
                        for name in names {
                            push_lex(&mut lex_names, name)?;
                        }
                    }
                    Stmt::Function(f) => {
                        if let Some(name) = &f.name {
                            push_lex(&mut lex_names, name.clone())?;
                        }
                    }
                    Stmt::Class(c) => {
                        if let Some(name) = &c.name {
                            push_lex(&mut lex_names, name.clone())?;
                        }
                    }
                    _ => collect_var_names(std::slice::from_ref(stmt), &mut var_names),
                }
            }
            ModuleItem::Export(export) => match export {
                ExportDeclaration::Declaration(stmt) => {
                    if validate_objects {
                        validate_statement(stmt)?;
                    }
                    let mut names = Vec::new();
                    match stmt {
                        Stmt::Declaration { kind, declarators } => {
                            for d in declarators {
                                bound_names(&d.target, &mut names);
                            }
                            if matches!(kind, DeclarationKind::Var) {
                                var_names.extend(names.iter().cloned());
                            } else {
                                for name in &names {
                                    push_lex(&mut lex_names, name.clone())?;
                                }
                            }
                        }
                        Stmt::Function(f) => {
                            if let Some(name) = &f.name {
                                names.push(name.clone());
                                push_lex(&mut lex_names, name.clone())?;
                            }
                        }
                        Stmt::Class(c) => {
                            if let Some(name) = &c.name {
                                names.push(name.clone());
                                push_lex(&mut lex_names, name.clone())?;
                            }
                        }
                        _ => {}
                    }
                    for name in names {
                        push_export(&mut exported_names, name)?;
                    }
                }
                ExportDeclaration::Default { local, statement } => {
                    if validate_objects {
                        validate_statement(statement)?;
                    }
                    push_export(&mut exported_names, "default".into())?;
                    if &**local != "*default*" && &**local != "default" {
                        push_lex(&mut lex_names, local.clone())?;
                    }
                }
                ExportDeclaration::Named { bindings, from, .. } => {
                    for (local, exported) in bindings {
                        push_export(&mut exported_names, exported.clone())?;
                        if from.is_none() {
                            local_exports.push(local.clone());
                        }
                    }
                }
                ExportDeclaration::All { alias, .. } => {
                    if let Some(alias) = alias {
                        push_export(&mut exported_names, alias.clone())?;
                    }
                }
            },
        }
    }

    for name in &var_names {
        if lex_names.contains(name) {
            return Err(syntax_error(&format!(
                "identifier '{name}' has already been declared"
            )));
        }
    }
    for name in &local_exports {
        if !lex_names.contains(name) && !var_names.contains(name) {
            return Err(syntax_error(&format!("module exports undeclared '{name}'")));
        }
    }
    Ok(())
}

fn validate_statements(stmts: &[Stmt]) -> Result<(), ScriptError> {
    for stmt in stmts {
        validate_statement(stmt)?;
    }
    Ok(())
}

fn validate_statement(stmt: &Stmt) -> Result<(), ScriptError> {
    match stmt {
        Stmt::Position(_) | Stmt::Empty | Stmt::Debugger | Stmt::Break(_) | Stmt::Continue(_) => {
            Ok(())
        }
        Stmt::Block(stmts) => validate_statements(stmts),
        Stmt::Expression(expr) | Stmt::Throw(expr) => validate_expression(expr),
        Stmt::Return(expr) => expr.as_ref().map_or(Ok(()), validate_expression),
        Stmt::Declaration { declarators, .. } => {
            for d in declarators {
                validate_pattern(&d.target)?;
                if let Some(init) = &d.init {
                    validate_expression(init)?;
                }
            }
            Ok(())
        }
        Stmt::If {
            test,
            consequent,
            alternate,
        } => {
            validate_expression(test)?;
            validate_statement(consequent)?;
            if let Some(alt) = alternate {
                validate_statement(alt)?;
            }
            Ok(())
        }
        Stmt::While { test, body } | Stmt::DoWhile { test, body } => {
            validate_expression(test)?;
            validate_statement(body)
        }
        Stmt::With { object, body } => {
            validate_expression(object)?;
            validate_statement(body)
        }
        Stmt::Labeled { body, .. } => validate_statement(body),
        Stmt::Switch {
            discriminant,
            cases,
        } => {
            validate_expression(discriminant)?;
            for case in cases {
                if let Some(test) = &case.test {
                    validate_expression(test)?;
                }
                validate_statements(&case.body)?;
            }
            Ok(())
        }
        Stmt::Try {
            block,
            handler,
            finalizer,
        } => {
            validate_statements(block)?;
            if let Some(handler) = handler {
                if let Some(param) = &handler.param {
                    validate_pattern(param)?;
                }
                validate_statements(&handler.body)?;
            }
            if let Some(fin) = finalizer {
                validate_statements(fin)?;
            }
            Ok(())
        }
        Stmt::For {
            init,
            test,
            update,
            body,
        } => {
            if let Some(init) = init {
                match init {
                    ForInit::Declaration { declarators, .. } => {
                        for d in declarators {
                            validate_pattern(&d.target)?;
                            if let Some(init) = &d.init {
                                validate_expression(init)?;
                            }
                        }
                    }
                    ForInit::Expression(expr) => validate_expression(expr)?,
                }
            }
            if let Some(test) = test {
                validate_expression(test)?;
            }
            if let Some(update) = update {
                validate_expression(update)?;
            }
            validate_statement(body)
        }
        Stmt::ForIn { left, right, body }
        | Stmt::ForOf {
            left, right, body, ..
        } => {
            match left {
                ForHead::Declaration { target, .. } | ForHead::Target(target) => {
                    validate_pattern(target)?;
                }
            }
            validate_expression(right)?;
            validate_statement(body)
        }
        Stmt::Function(function) => validate_function(function),
        Stmt::Class(class) => validate_class(class),
    }
}

fn validate_function(function: &FunctionNode) -> Result<(), ScriptError> {
    for param in &function.params {
        validate_pattern(param)?;
    }
    if let Some(rest) = &function.rest {
        validate_pattern(rest)?;
    }
    validate_statements(&function.body)
}

fn validate_class(class: &ClassNode) -> Result<(), ScriptError> {
    for decorator in &class.decorators {
        validate_expression(decorator)?;
    }
    if let Some(superclass) = &class.superclass {
        validate_expression(superclass)?;
    }
    if let Some(ctor) = &class.constructor {
        validate_function(ctor)?;
    }
    for member in &class.members {
        for decorator in &member.decorators {
            validate_expression(decorator)?;
        }
        if let PropertyKey::Computed(key) = &member.key {
            validate_expression(key)?;
        }
        if let Some(func) = &member.function {
            validate_function(func)?;
        }
    }
    Ok(())
}

fn validate_pattern(pattern: &Pattern) -> Result<(), ScriptError> {
    match pattern {
        Pattern::Identifier(_) => Ok(()),
        Pattern::Expression(expr) => validate_expression(expr),
        Pattern::Object { properties, rest } => {
            for (key, value) in properties {
                if let PropertyKey::Computed(key) = key {
                    validate_expression(key)?;
                }
                validate_pattern(value)?;
            }
            if let Some(rest) = rest {
                validate_pattern(rest)?;
            }
            Ok(())
        }
        Pattern::Array { elements, rest } => {
            for elem in elements.iter().flatten() {
                validate_pattern(elem)?;
            }
            if let Some(rest) = rest {
                validate_pattern(rest)?;
            }
            Ok(())
        }
        Pattern::Default { target, default } => {
            validate_pattern(target)?;
            validate_expression(default)
        }
    }
}

fn validate_expression(expr: &Expr) -> Result<(), ScriptError> {
    match expr {
        Expr::Number(_)
        | Expr::BigInt(_)
        | Expr::String(_)
        | Expr::Bool(_)
        | Expr::Null
        | Expr::Regex { .. }
        | Expr::This
        | Expr::NewTarget
        | Expr::ImportMeta
        | Expr::Identifier(_) => Ok(()),
        Expr::Template { expressions, .. } => {
            for e in expressions {
                validate_expression(e)?;
            }
            Ok(())
        }
        Expr::TaggedTemplate {
            tag, expressions, ..
        } => {
            validate_expression(tag)?;
            for e in expressions {
                validate_expression(e)?;
            }
            Ok(())
        }
        Expr::Array(elements) => {
            for elem in elements {
                match elem {
                    ArrayElement::Hole => {}
                    ArrayElement::Item(e) | ArrayElement::Spread(e) => validate_expression(e)?,
                }
            }
            Ok(())
        }
        Expr::Object(properties) => {
            let mut proto_count = 0usize;
            for prop in properties {
                match prop {
                    ObjectProperty::CoverInit(..) => {
                        return Err(syntax_error("invalid shorthand property initializer"));
                    }
                    ObjectProperty::Prototype(value) => {
                        proto_count += 1;
                        if proto_count > 1 {
                            return Err(syntax_error(
                                "duplicate __proto__ fields are not allowed in object literals",
                            ));
                        }
                        validate_expression(value)?;
                    }
                    ObjectProperty::Value(key, value) => {
                        if let PropertyKey::Computed(k) = key {
                            validate_expression(k)?;
                        }
                        validate_expression(value)?;
                    }
                    ObjectProperty::Method { key, function, .. } => {
                        if let PropertyKey::Computed(k) = key {
                            validate_expression(k)?;
                        }
                        validate_function(function)?;
                    }
                    ObjectProperty::Spread(value) => validate_expression(value)?,
                }
            }
            Ok(())
        }
        Expr::Function(function) => validate_function(function),
        Expr::Class(class) => validate_class(class),
        Expr::Member { object, .. }
        | Expr::PrivateMember { object, .. }
        | Expr::PrivateIn { object, .. } => validate_expression(object),
        Expr::Index { object, index, .. } => {
            validate_expression(object)?;
            validate_expression(index)
        }
        Expr::SuperMember(key) => {
            if let PropertyKey::Computed(k) = key {
                validate_expression(k)?;
            }
            Ok(())
        }
        Expr::Call {
            callee, arguments, ..
        }
        | Expr::New { callee, arguments } => {
            validate_expression(callee)?;
            for arg in arguments {
                match arg {
                    Argument::Value(e) | Argument::Spread(e) => validate_expression(e)?,
                }
            }
            Ok(())
        }
        Expr::SuperCall(arguments) => {
            for arg in arguments {
                match arg {
                    Argument::Value(e) | Argument::Spread(e) => validate_expression(e)?,
                }
            }
            Ok(())
        }
        Expr::Unary { argument, .. }
        | Expr::Await(argument)
        | Expr::OptionalChain(argument)
        | Expr::Update {
            target: argument, ..
        } => validate_expression(argument),
        Expr::Yield { argument, .. } => argument.as_deref().map_or(Ok(()), validate_expression),
        Expr::Binary { left, right, .. } | Expr::Logical { left, right, .. } => {
            validate_expression(left)?;
            validate_expression(right)
        }
        Expr::Assign { target, value, .. } => {
            validate_pattern(target)?;
            validate_expression(value)
        }
        Expr::Conditional {
            test,
            consequent,
            alternate,
        } => {
            validate_expression(test)?;
            validate_expression(consequent)?;
            validate_expression(alternate)
        }
        Expr::Sequence(items) | Expr::Disposal(_, items) => {
            for e in items {
                validate_expression(e)?;
            }
            Ok(())
        }
        Expr::DynamicImport {
            specifier, options, ..
        } => {
            validate_expression(specifier)?;
            if let Some(opt) = options {
                validate_expression(opt)?;
            }
            Ok(())
        }
    }
}

pub(super) fn parse_script(source: &str) -> Result<Script, ScriptError> {
    let mut parser = Parser::new(source);
    parser.context.in_function = false;
    parser.parse_script()
}

// eval code, which a strict caller makes strict whatever its own directives say,
// and which may use what the code around the call allows
pub(super) fn parse_eval_js(
    source: &super::JsStr,
    strict: bool,
    context: EvalContext,
) -> Result<Script, ScriptError> {
    let lexer = Lexer::new_with_surrogates(source.as_str(), source.surrogate_byte_map());
    let mut parser = Parser::from_lexer(lexer);
    parser.context.strict = strict;
    parser.context.allow_new_target = context.new_target;
    parser.context.allow_super_member = context.super_member;
    parser.context.allow_super_call = context.super_call;
    parser.context.in_class_field = context.class_field;
    parser.parse_script()
}

pub(super) fn parse_module(source: &str) -> Result<Module, ScriptError> {
    Parser::new_module(source).parse_module()
}

// a function body for the Function constructor: parameters and body text are parsed together
pub(super) fn parse_function_source(
    parameters: &str,
    body: &str,
    is_async: bool,
    is_generator: bool,
) -> Result<(Rc<FunctionNode>, String), ScriptError> {
    let source = format!(
        "({}function{} anonymous({parameters}\n) {{\n{body}\n}})",
        if is_async { "async " } else { "" },
        if is_generator { "*" } else { "" }
    );
    match Parser::new(&source).parse_standalone_expression()? {
        Expr::Function(function) => Ok((function, source)),
        _ => Err(ScriptError {
            offset: 0,
            message: "invalid function source".to_string(),
            name: "SyntaxError".to_string(),
        }),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn script(source: &str) -> Vec<Stmt> {
        let mut body = parse_script(source)
            .unwrap_or_else(|error| panic!("{source}: {} at {}", error.message, error.offset))
            .body;
        body.retain(|statement| !matches!(statement, Stmt::Position(_)));
        body
    }

    fn expression(source: &str) -> Expr {
        match script(source).remove(0) {
            Stmt::Expression(expression) => expression,
            other => panic!("expected an expression statement, got {other:?}"),
        }
    }

    fn fails(source: &str) {
        assert!(parse_script(source).is_err(), "{source} should not parse");
    }

    #[test]
    fn operators_follow_javascript_precedence_and_associativity() {
        let Expr::Binary {
            operator: BinaryOperator::Add,
            right,
            ..
        } = expression("a + b * c ** d ** e")
        else {
            panic!("addition is outermost");
        };
        let Expr::Binary {
            operator: BinaryOperator::Multiply,
            right,
            ..
        } = *right
        else {
            panic!("multiplication binds next");
        };
        assert!(matches!(
            *right,
            Expr::Binary {
                operator: BinaryOperator::Exponent,
                right: ref inner,
                ..
            } if matches!(**inner, Expr::Binary { operator: BinaryOperator::Exponent, .. })
        ));
        assert!(matches!(
            expression("a ?? (b || c)"),
            Expr::Logical {
                operator: LogicalOperator::Nullish,
                ..
            }
        ));
        assert!(matches!(
            expression("x = y += 2"),
            Expr::Assign {
                operator: AssignOperator::Assign,
                ..
            }
        ));
        assert!(matches!(expression("a, b, c"), Expr::Sequence(items) if items.len() == 3));
        fails("-a ** 2");
    }

    #[test]
    fn statements_cover_every_control_form() {
        let body = script(
            "var a = 1, b; let [c, ...d] = e; const {f, g: h = 2, ...i} = j;
             for (let k = 0; k < 3; k++) { if (k) continue; else break; }
             for (const key in object) {} for (x.y of list) {} outer: while (true) { break outer; }
             do x++; while (x < 9) switch (v) { case 1: f(); default: g(); }
             try { risky(); } catch { } finally { done(); } label: { }
             function* gen() { yield 1; yield* other(); }
             async function load() { await fetch(); for await (const chunk of stream) {} }",
        );
        assert_eq!(body.len(), 13);
        assert!(
            matches!(&body[0], Stmt::Declaration { kind: DeclarationKind::Var, declarators } if declarators.len() == 2)
        );
        assert!(matches!(&body[3], Stmt::For { .. }));
        assert!(matches!(&body[4], Stmt::ForIn { .. }));
        assert!(matches!(
            &body[5],
            Stmt::ForOf {
                left: ForHead::Target(Pattern::Expression(_)),
                ..
            }
        ));
        assert!(matches!(&body[8], Stmt::Switch { cases, .. } if cases.len() == 2));
        assert!(matches!(&body[11], Stmt::Function(function) if function.is_generator));
        let Stmt::Declaration { declarators, .. } = &body[2] else {
            panic!("const declaration");
        };
        let mut names = Vec::new();
        bound_names(&declarators[0].target, &mut names);
        assert_eq!(names, ["f", "h", "i"].map(Name::from).to_vec());
    }

    #[test]
    fn automatic_semicolons_respect_restricted_productions() {
        let body = script("let a = 1\nlet b = a\n++b\nfunction f() { return\n42 }");
        assert_eq!(body.len(), 4);
        assert!(matches!(
            &body[2],
            Stmt::Expression(Expr::Update { prefix: true, .. })
        ));
        let Stmt::Function(function) = &body[3] else {
            panic!("function declaration");
        };
        let statements: Vec<_> = function
            .body
            .iter()
            .filter(|statement| !matches!(statement, Stmt::Position(_)))
            .collect();
        assert_eq!(statements.len(), 2);
        assert!(matches!(statements[0], Stmt::Return(None)));
        fails("a b");
        fails("throw\nerror");
    }

    #[test]
    fn large_literals_release_consumed_tokens_within_the_expression() {
        let source = format!("[{}42]", "0,".repeat(10_000));
        let mut parser = Parser::new(&source);
        let expr = parser.parse_expression(true).unwrap();
        assert!(matches!(expr, Expr::Array(items) if items.len() == 10_001));
        parser.expect_eof().unwrap();
        assert!(parser.tokens.len() < 256);
    }

    #[test]
    fn long_arrow_lookahead_can_rewind_across_regex_and_template_rescans() {
        let head = format!("(a = [{} /x/g, `a${{x}}b`], b = a)", "0,".repeat(500));
        assert!(matches!(expression(&head), Expr::Sequence(items) if items.len() == 2));
        let arrow = format!("{head} => b");
        assert!(
            matches!(expression(&arrow), Expr::Function(f) if f.kind == FunctionKind::Arrow && f.params.len() == 2)
        );
    }

    #[test]
    fn arrow_lookahead_rewinds_near_a_token_window_boundary() {
        for prefix in 60..70 {
            for tail in ["0", "/x/g, `a${x}b`"] {
                let source = format!(
                    "[{}(a = [{}{tail}], b = a)]",
                    "0,".repeat(prefix),
                    "0,".repeat(200)
                );
                assert!(
                    matches!(expression(&source), Expr::Array(items) if items.len() == prefix + 1)
                );
            }
        }
    }

    #[test]
    fn arrows_regexes_templates_and_optional_chains_parse() {
        assert!(
            matches!(expression("(a, {b}, [c] = [], ...d) => a"), Expr::Function(f) if f.kind == FunctionKind::Arrow && f.params.len() == 3 && f.rest.is_some())
        );
        assert!(matches!(expression("async x => await x"), Expr::Function(f) if f.is_async));
        assert!(matches!(expression("(a + b)"), Expr::Binary { .. }));
        assert!(matches!(
            expression("x = /a[/]b/g.test(y) / 2"),
            Expr::Assign { .. }
        ));
        assert!(
            matches!(expression("`a${b}c${`d${e}`}`"), Expr::Template { quasis, expressions } if quasis.len() == 3 && expressions.len() == 2)
        );
        assert!(
            matches!(expression("tag`x${1}y`"), Expr::TaggedTemplate { raw, .. } if raw.len() == 2)
        );
        assert!(matches!(
            expression("a?.b.c?.[d]?.(e)"),
            Expr::OptionalChain(_)
        ));
        assert!(matches!(expression("new a.b.C(1).d"), Expr::Member { .. }));
        assert!(
            matches!(expression("new Foo"), Expr::New { arguments, .. } if arguments.is_empty())
        );
        assert!(
            matches!(expression("[a, b] = [b, a]"), Expr::Assign { target, .. } if matches!(*target, Pattern::Array { .. }))
        );
        assert!(
            matches!(expression("({a = 1, b: {c}} = obj)"), Expr::Assign { target, .. } if matches!(*target, Pattern::Object { .. }))
        );
        assert!(matches!(
            expression("obj.class + obj.default + obj.new"),
            Expr::Binary { .. }
        ));
    }

    #[test]
    fn object_literals_take_every_property_form() {
        let Expr::Object(properties) = expression(
            "({ a, b: 1, 'c': 2, 3: 4, [d]: 5, e() {}, get f() { return 1 }, set f(v) {}, async g() {}, *h() {}, async *i() {}, ...j, __proto__: k, get: 1, set() {}, async: 2 })",
        ) else {
            panic!("object literal");
        };
        assert_eq!(properties.len(), 16);
        assert!(
            matches!(&properties[3], ObjectProperty::Value(PropertyKey::Static(key), _) if &**key == "3")
        );
        assert!(matches!(
            &properties[6],
            ObjectProperty::Method {
                kind: MethodKind::Getter,
                ..
            }
        ));
        assert!(matches!(&properties[12], ObjectProperty::Prototype(_)));
        assert!(
            matches!(&properties[13], ObjectProperty::Value(PropertyKey::Static(key), _) if &**key == "get")
        );
    }

    #[test]
    fn classes_take_fields_accessors_private_names_and_static_blocks() {
        let body = script(
            "class A extends B.C { #x = 1; static count = 0; y; constructor(v) { super(v); this.#x = v; }
               get x() { return this.#x } set x(v) { this.#x = v } static create() { return new A(1) }
               #secret() { return super.method() } static { A.count = 1 } async *stream() {} has(o) { return #x in o } }",
        );
        let Stmt::Class(class) = &body[0] else {
            panic!("class");
        };
        assert!(class.superclass.is_some());
        assert_eq!(
            class.constructor.as_ref().map(|c| c.kind),
            Some(FunctionKind::DerivedConstructor)
        );
        assert_eq!(class.members.len(), 10);
        assert!(
            class
                .members
                .iter()
                .any(|member| member.kind == ClassMemberKind::StaticBlock)
        );
        assert!(class.members.iter().any(
            |member| matches!(&member.key, PropertyKey::Private(name) if &**name == "secret")
        ));
        fails("class A { constructor() { super() } }");
        fails("function f() { super.x }");
    }

    #[test]
    fn modules_parse_every_import_and_export_form() {
        let mut module = parse_module(
            "import a, { b as c, default as d } from './x.js'; import * as ns from './y.js'; import './z.js';
             import json from './data.json' with { type: 'json' };
             export const e = 1, f = 2; export function g() {} export class H {}
             export { e as default2, f as f2 }; export * from './w.js'; export * as all from './v.js';
             export { q as r } from './u.js'; export default async function () {}
             const top = await import('./late.js'); console.log(import.meta.url);",
        )
        .unwrap_or_else(|error| panic!("{} at {}", error.message, error.offset));
        module
            .items
            .retain(|item| !matches!(item, ModuleItem::Statement(Stmt::Position(_))));
        assert_eq!(module.items.len(), 14);
        assert!(
            matches!(&module.items[0], ModuleItem::Import(import) if import.bindings.len() == 3)
        );
        assert!(
            matches!(&module.items[11], ModuleItem::Export(ExportDeclaration::Default { local, .. }) if &**local == "default")
        );
    }

    #[test]
    fn strict_mode_and_reserved_words_are_enforced() {
        fails("'use strict'; var let = 1;");
        fails("'use strict'; delete x;");
        assert!(parse_script("var let = 1; var yield = 2;").is_ok());
        fails("var class = 1;");
        fails("function* g() { var yield = 1; }");
        fails("async function f() { var await = 1; }");
        fails("return 1");
        assert!(parse_script("function f() { 'use strict'; return 1 }").is_ok());
    }

    #[test]
    fn function_constructor_sources_parse() {
        let (function, _) = parse_function_source("a, b = 2", "return a + b", false, false)
            .expect("function source");
        assert_eq!(function.params.len(), 2);
        assert_eq!(function.length(), 1);
    }

    #[test]
    fn early_errors_match_spec_for_escapes_strict_params_and_literals() {
        fails("var \\u0069f = 1;");
        fails("function f(a = 1) { 'use strict'; }");
        fails("function f(a, a) { 'use strict'; }");
        fails("const f = (a, a) => a;");
        fails("({ __proto__: null, __proto__: {} })");
        fails("({ a = 1 })");
        fails("if (true) function* g() {}");
        fails("if (true) async function f() {}");
        fails("if (true) let [a] = [1];");
        fails("'use strict'; 010;");
        fails("'use strict'; '\\1';");
        fails("0_1");
        assert!(parse_script("({ a = 1 } = {})").is_ok());
        assert!(parse_script("({ __proto__: null, ['__proto__']: 1 })").is_ok());
        assert!(parse_script("if (true) function f() {}").is_ok());
        // coalesce chaining, assignment target type, strict update, labelled functions, for lexical
        fails("a ?? b || c");
        fails("a || b ?? c");
        fails("a ?? b && c");
        fails("a && b ?? c");
        assert!(parse_script("(a ?? b) || c; a ?? (b && c);").is_ok());
        fails("({}) = 1;");
        fails("() => ({}) = 1;");
        fails("(x = y) = 1;");
        fails("'use strict'; eval++;");
        fails("'use strict'; --arguments;");
        fails("function* g(a = yield) {}");
        fails("async function* g(a = await 1) {}");
        fails("function* g() { (a = yield) => {}; }");
        fails("async () => { (a = await/r/g) => {}; };");
        fails("class C { #x; m() { #x in #x in this; } }");
        fails("class C { #x; m() { for (#x in this;;) break; } }");
        fails("class C { static get #x() {} set #x(v) {} }");
        fails("class C { static { return; } }");
        fails("class C { static { x: x: 0; } }");
        fails("class C { static { (class { [argument\\u0073]() {} }); } }");
        fails("for (;;) a: function f() {}");
        fails("if (true) a: function f() {}");
        fails("while (false) a: function f() {}");
        fails("for (let a of []) { var a; }");
        fails("for (const [a, a] of []) {}");
        fails("for (let let of []) {}");
        fails("for (async of []) ;");
        fails("let\nlet;");
        fails("const\nlet = 1;");
        assert!(parse_script("a: function f() {}").is_ok());
        // parenthesized assignment with template literals must rewind rescans when not an arrow
        assert!(parse_script("({ a } = (r = new ec({ name: `${t.name}#start`, k: 1 })));").is_ok());
        assert!(parse_script("(b = pma(`/goto?url=${b}`, a, 'x'));").is_ok());
        assert!(parse_script("async(a = `x${b}y`);").is_ok());
    }

    #[test]
    fn wave6_nested_parenthesized_assignments_avoid_arrow_backtrack_blowup() {
        let mut expr = "1".to_string();
        for i in 0..40 {
            expr = format!("(v{i} = {expr})");
        }
        let parse = move || {
            let started = std::time::Instant::now();
            assert!(parse_script(&format!("{expr};")).is_ok());
            started.elapsed()
        };
        // a debug build takes tens of kilobytes of stack for each level
        let took = std::thread::Builder::new()
            .stack_size(16 << 20)
            .spawn(parse)
            .expect("a thread should start")
            .join()
            .expect("the source should parse");
        assert!(
            took < std::time::Duration::from_secs(1),
            "nested parenthesized assignments took too long: {took:?}"
        );
    }

    #[test]
    fn source_nested_without_end_is_a_range_error() {
        for (open, close) in [("(", ")"), ("[", "]"), ("!", ""), ("{", "}"), ("x=>", "")] {
            let source = format!("{}1{}", open.repeat(200_000), close.repeat(200_000));
            let error = parse_script(&source).expect_err("the nesting is too deep");
            assert_eq!(error.name, "RangeError", "{open}");
        }
    }
}
