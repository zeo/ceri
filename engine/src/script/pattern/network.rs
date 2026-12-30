use super::{Flags, Node, parse_pattern};

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum NetworkRegexError {
    Syntax,
    Size,
}

use NetworkRegexError::{Size, Syntax};

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum Step {
    Byte(u8, u8),
    Fork(u8, u8),
    Start(u8),
    End(u8),
    Boundary(bool, u8),
    Accept,
}

#[derive(Debug, Eq, PartialEq)]
pub struct NetworkRegex {
    steps: Box<[Step]>,
    masks: Box<[u128]>,
    entry: u8,
    literal: Box<[u8]>,
}

impl NetworkRegex {
    pub fn compile(source: &str, sensitive: bool) -> Result<Self, NetworkRegexError> {
        if source.len() > 2048 {
            return Err(Size);
        }
        let (source, sensitive) = if let Some(text) = source.strip_prefix("(?i)") {
            (text, false)
        } else if let Some(text) = source.strip_prefix("(?-i)") {
            (text, true)
        } else {
            (source, sensitive)
        };
        let source = normalize(source)?;
        let flags = Flags::parse(if sensitive { "u" } else { "iu" }).map_err(|_| Syntax)?;
        let (node, _, _) = parse_pattern(&source, flags).map_err(|_| Syntax)?;
        let mut builder = Builder {
            steps: vec![Step::Accept],
            masks: Vec::new(),
            remaining: 4096,
        };
        let entry = builder.compile(&node, 0)?;
        let literal = required_literal(&node);
        if builder.steps.len() * size_of::<Step>()
            + builder.masks.len() * size_of::<u128>()
            + literal.len()
            >= 2048
        {
            return Err(Size);
        }
        Ok(Self {
            steps: builder.steps.into_boxed_slice(),
            masks: builder.masks.into_boxed_slice(),
            entry,
            literal,
        })
    }

    pub fn required_literal(&self) -> &[u8] {
        &self.literal
    }

    pub fn is_match(&self, url: &str) -> bool {
        if !url.is_ascii() {
            return false;
        }
        let text = url.as_bytes();
        let start = 1u128 << self.entry;
        let anchored = matches!(self.steps[self.entry as usize], Step::Start(_));
        let word = |c: &u8| c.is_ascii_alphanumeric() || *c == b'_';
        // visit each instruction at most once per input position, including empty loops
        let mut pending = start;
        for i in 0..=text.len() {
            let byte = text.get(i);
            let mut seen = 0u128;
            let mut next = 0u128;
            while pending != 0 {
                let pc = pending.trailing_zeros() as usize;
                pending &= pending - 1;
                seen |= 1u128 << pc;
                match self.steps[pc] {
                    Step::Accept => return true,
                    Step::Byte(set, to) => {
                        if let Some(b) = byte
                            && self.masks[set as usize] & (1u128 << b) != 0
                        {
                            next |= 1u128 << to;
                        }
                    }
                    Step::Fork(a, b) => pending |= (1u128 << a) | (1u128 << b),
                    Step::Start(to) if i == 0 => pending |= 1u128 << to,
                    Step::End(to) if i == text.len() => pending |= 1u128 << to,
                    Step::Boundary(want, to) => {
                        let left = i > 0 && word(&text[i - 1]);
                        if (left != byte.is_some_and(word)) == want {
                            pending |= 1u128 << to;
                        }
                    }
                    _ => {}
                }
                pending &= !seen;
            }
            if anchored && next == 0 {
                return false;
            }
            pending = if anchored { next } else { next | start };
        }
        false
    }
}

fn normalize(source: &str) -> Result<String, NetworkRegexError> {
    if !source.is_ascii() {
        return Err(Syntax);
    }
    let mut group_depth = 0usize;
    let mut class = false;
    let mut out = String::with_capacity(source.len());
    let mut chars = source.as_bytes().iter().copied().enumerate();
    while let Some((pos, b)) = chars.next() {
        match b {
            b'\\' => {
                let (_, escape) = chars.next().ok_or(Syntax)?;
                match escape {
                    b'A' if !class => out.push('^'),
                    b'z' if !class => out.push('$'),
                    b'a' => out.push('\x07'),
                    b'v' => out.push('\x0b'),
                    b'b' | b'B' if class => return Err(Syntax),
                    b if b"dDsSwWbBfnrtx^$\\.*+?()[]{}|".contains(&b) => {
                        out.push('\\');
                        out.push(b as char);
                    }
                    b'-' if class => out.push_str(r"\-"),
                    b if b.is_ascii_punctuation() || b == b' ' => out.push(b as char),
                    _ => return Err(Syntax),
                }
                continue;
            }
            b'[' => {
                if class || source[pos..].starts_with("[]") || source[pos..].starts_with("[^]") {
                    return Err(Syntax);
                }
                class = true;
            }
            b']' => class = false,
            b'(' if !class => {
                let tail = &source[pos..];
                if tail.starts_with("(?") && !tail.starts_with("(?:") {
                    let name = tail
                        .strip_prefix("(?<")
                        .or_else(|| tail.strip_prefix("(?P<"))
                        .ok_or(Syntax)?;
                    let (name, _) = name.split_once('>').ok_or(Syntax)?;
                    if name.is_empty()
                        || !name.bytes().all(|c| c.is_ascii_alphanumeric() || c == b'_')
                    {
                        return Err(Syntax);
                    }
                    chars.nth(tail.find('>').ok_or(Syntax)? - 1);
                }
                group_depth += 1;
                if group_depth > 32 {
                    return Err(Size);
                }
            }
            b')' if !class => group_depth = group_depth.checked_sub(1).ok_or(Syntax)?,
            _ => {}
        }
        out.push(b as char);
    }
    Ok(out)
}

fn required_literal(node: &Node) -> Box<[u8]> {
    let Node::Concat(nodes) = node else {
        return Box::default();
    };
    let mut literal = Vec::new();
    let mut longest = Vec::new();
    for piece in nodes {
        if let Node::Char(c, _) = piece
            && *c < 128
        {
            literal.push((*c as u8).to_ascii_lowercase());
        } else {
            if literal.len() > longest.len() {
                std::mem::swap(&mut literal, &mut longest);
            }
            literal.clear();
        }
    }
    if literal.len() > longest.len() {
        longest = literal;
    }
    longest.into_boxed_slice()
}

struct Builder {
    steps: Vec<Step>,
    masks: Vec<u128>,
    remaining: usize,
}

impl Builder {
    fn push(&mut self, step: Step) -> Result<u8, NetworkRegexError> {
        let id = self.steps.len();
        if id >= u128::BITS as usize {
            return Err(Size);
        }
        self.steps.push(step);
        Ok(id as u8)
    }

    fn byte(&mut self, mask: u128, next: u8) -> Result<u8, NetworkRegexError> {
        let set = match self.masks.iter().position(|m| *m == mask) {
            Some(i) => i,
            None => {
                self.masks.push(mask);
                self.masks.len() - 1
            }
        };
        self.push(Step::Byte(set as u8, next))
    }

    fn compile(&mut self, node: &Node, mut next: u8) -> Result<u8, NetworkRegexError> {
        self.remaining = self.remaining.checked_sub(1).ok_or(Size)?;
        match node {
            Node::Empty => Ok(next),
            Node::Char(c, fold) if *c < 128 => {
                let b = *c as u8;
                let mask = if *fold {
                    (1u128 << b.to_ascii_lowercase()) | (1u128 << b.to_ascii_uppercase())
                } else {
                    1u128 << b
                };
                self.byte(mask, next)
            }
            Node::Any(_) => self.byte(!(1u128 << b'\n'), next),
            Node::Class(class) if class.properties.is_empty() => {
                let mut mask = 0u128;
                for &(lo, hi) in &class.ranges {
                    for c in lo..=hi.min(127) {
                        let b = c as u8;
                        mask |= 1u128 << b;
                        if class.ignore_case {
                            mask |= (1u128 << b.to_ascii_lowercase())
                                | (1u128 << b.to_ascii_uppercase());
                        }
                    }
                }
                self.byte(if class.negated { !mask } else { mask }, next)
            }
            Node::Start(false) => self.push(Step::Start(next)),
            Node::End(false) => self.push(Step::End(next)),
            Node::Boundary(positive, _) => self.push(Step::Boundary(*positive, next)),
            Node::Group(child, _) => self.compile(child, next),
            Node::Concat(nodes) => {
                for child in nodes.iter().rev() {
                    next = self.compile(child, next)?;
                }
                Ok(next)
            }
            Node::Alternate(nodes) => {
                let (first, rest) = nodes.split_first().ok_or(Syntax)?;
                let mut entry = self.compile(first, next)?;
                for child in rest {
                    let other = self.compile(child, next)?;
                    entry = self.push(Step::Fork(entry, other))?;
                }
                Ok(entry)
            }
            Node::Repeat { node, min, max, .. } => {
                if *min > 1000 || max.is_some_and(|n| n > 1000) {
                    return Err(Syntax);
                }
                let mut required = *min;
                if let Some(max) = *max {
                    for _ in *min..max {
                        let take = self.compile(node, next)?;
                        next = self.push(Step::Fork(take, next))?;
                    }
                } else {
                    let loop_to = self.push(Step::Fork(next, next))?;
                    let body = self.compile(node, loop_to)?;
                    self.steps[loop_to as usize] = Step::Fork(body, next);
                    if required > 0 {
                        required -= 1;
                        next = body;
                    } else {
                        next = loop_to;
                    }
                }
                for _ in 0..required {
                    next = self.compile(node, next)?;
                }
                Ok(next)
            }
            _ => Err(Syntax),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn address_patterns_match_branches_counts_and_class_boundaries() {
        for (regex, address, want) in [
            (
                r"^http://(www\.)?[^.]+\.[^.]+(:|/|$)",
                "http://www.example.org/page",
                true,
            ),
            (
                r"^http://(www\.)?[^.]+\.[^.]+(:|/|$)",
                "http://cdn.example.org/page",
                false,
            ),
            (
                r"^http://(www\.)?[^.]+\.[^.]+(:|/|$)",
                "https://example.org/",
                false,
            ),
            (
                r"/(?:cdn|img)/[a-z0-9_]{2,5}\.gif(?:\?|$)",
                "https://x.test/img/0_A.gif?v=2",
                true,
            ),
            (
                r"/(?:cdn|img)/[a-z0-9_]{2,5}\.gif(?:\?|$)",
                "https://x.test/cdn/123456.gif",
                false,
            ),
            (r"\b(px|analytics)\b", "https://x.test/analytics.js", true),
            (
                r"\b(px|analytics)\b",
                "https://x.test/analytics_suite.js",
                false,
            ),
            (
                r"^https?:\/\/\w+\.test\/\d{2,}$",
                "http://www.test/301",
                true,
            ),
            (
                r"^https?:\/\/\w+\.test\/\d{2,}$",
                "https://www.test/1",
                false,
            ),
            (r"a(?:b?|b+)*z", "baz", true),
            (r"^b{0,3}x$", "bbbx", true),
            (r"^b{0,3}x$", "bbbbx", false),
            (r"^b{0,3}x$", "x", true),
            (r"a{3,}a$", "aaa", false),
            (r"a{3,}a$", "aaaa", true),
            (r"(\.css|\.js)$", "x.JS", true),
            (r"^.*!$", "x.js", false),
            (r"ab|c", "a", false),
            (r"^$", "", true),
            (
                r"\Ahttp\:\/\/(?<domain>example)\-(?P<name>test)\z",
                "http://example-test",
                true,
            ),
            (
                r"^https?://[a-z0-9]{8}\-[0-9a-f]{4}\-",
                "https://abc1def2-42fa-",
                true,
            ),
            (r"[a\-z]", "x", false),
            (r"[a\-z]", "-", true),
            (r"\\-", "\\-", true),
        ] {
            let filter = NetworkRegex::compile(regex, false).unwrap();
            assert_eq!(filter.is_match(address), want, "{regex} {address}");
            if want {
                let key = std::str::from_utf8(filter.required_literal()).unwrap();
                assert!(address.to_ascii_lowercase().contains(key));
            }
        }
        assert!(
            !NetworkRegex::compile("Case", true)
                .unwrap()
                .is_match("case")
        );
        assert!(
            NetworkRegex::compile("(?i)Case", true)
                .unwrap()
                .is_match("case")
        );
    }
    #[test]
    fn address_patterns_reject_unsupported_syntax_and_limit_expansion() {
        for pattern in [
            r"(abc)\1",
            r"foo(?=bar)",
            r"(?<=start)end",
            "[",
            r"\u0061",
            "a{1001}",
            r"[\b]",
            r"[[:alpha:]]",
        ] {
            assert_eq!(
                NetworkRegex::compile(pattern, false),
                Err(Syntax),
                "{pattern}"
            );
        }
        for pattern in ["a{500}", "(a{20}){20}", "(((){999}){999}){999}"] {
            assert_eq!(
                NetworkRegex::compile(pattern, false),
                Err(Size),
                "{pattern}"
            );
        }
        let re = NetworkRegex::compile(r"^(a|aa|aaa)*b$", false).unwrap();
        assert!(!re.is_match(&"a".repeat(4096)));
    }
}
