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
    Save(u8, u8),
    Accept,
}

impl Step {
    fn assertion(self, text: &[u8], i: usize) -> Option<u8> {
        let word = |c: &u8| c.is_ascii_alphanumeric() || *c == b'_';
        match self {
            Step::Start(to) if i == 0 => Some(to),
            Step::End(to) if i == text.len() => Some(to),
            Step::Boundary(want, to) => {
                let left = i > 0 && word(&text[i - 1]);
                ((left != text.get(i).is_some_and(word)) == want).then_some(to)
            }
            _ => None,
        }
    }
}

#[derive(Debug, Eq, PartialEq)]
pub struct NetworkRegex {
    groups: u8,
    steps: Box<[Step]>,
    masks: Box<[u128]>,
    entry: u8,
    literal: Box<[u8]>,
}

impl NetworkRegex {
    pub fn compile(source: &str, sensitive: bool) -> Result<Self, NetworkRegexError> {
        Self::build(source, sensitive, false)
    }

    pub fn compile_capturing(source: &str, sensitive: bool) -> Result<Self, NetworkRegexError> {
        Self::build(source, sensitive, true)
    }

    fn build(source: &str, sensitive: bool, capturing: bool) -> Result<Self, NetworkRegexError> {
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
        let (node, groups, _) = parse_pattern(&source, flags).map_err(|_| Syntax)?;
        let mut builder = Builder {
            steps: vec![Step::Accept],
            masks: Vec::new(),
            remaining: 4096,
            capturing,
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
            groups: if capturing {
                (groups - 1).min(9) as u8
            } else {
                0
            },
            steps: builder.steps.into_boxed_slice(),
            masks: builder.masks.into_boxed_slice(),
            entry,
            literal,
        })
    }

    pub fn required_literal(&self) -> &[u8] {
        &self.literal
    }

    pub fn capture_count(&self) -> usize {
        self.groups as usize
    }

    pub fn capture_ranges(&self, url: &str) -> Option<[Option<std::ops::Range<usize>>; 10]> {
        if !url.is_ascii() || url.len() >= u32::MAX as usize {
            return None;
        }
        let bytes = url.as_bytes();
        let start = |i: usize| {
            let mut offsets = [u32::MAX; 20];
            offsets[0] = i as u32;
            (self.entry, offsets)
        };
        let mut pending = vec![start(0)];
        let mut next = Vec::new();
        let mut matched = None;
        for i in 0..=bytes.len() {
            let mut seen = 0u128;
            // the first arrival at an instruction has priority over every later path to it
            while let Some((pc, mut offsets)) = pending.pop() {
                let bit = 1u128 << pc;
                if seen & bit != 0 {
                    continue;
                }
                seen |= bit;
                match self.steps[pc as usize] {
                    Step::Accept => {
                        offsets[1] = i as u32;
                        matched = Some(offsets);
                        pending.clear();
                        break;
                    }
                    Step::Byte(set, to) => {
                        if let Some(byte) = bytes.get(i)
                            && self.masks[set as usize] & (1u128 << byte) != 0
                        {
                            next.push((to, offsets));
                        }
                    }
                    Step::Fork(first, second) => {
                        pending.push((second, offsets));
                        pending.push((first, offsets));
                    }
                    Step::Save(slot, to) => {
                        offsets[slot as usize] = i as u32;
                        pending.push((to, offsets));
                    }
                    step => {
                        if let Some(to) = step.assertion(bytes, i) {
                            pending.push((to, offsets));
                        }
                    }
                }
            }
            if matched.is_none() && i < bytes.len() {
                next.push(start(i + 1));
            }
            if next.is_empty() {
                break;
            }
            next.reverse();
            std::mem::swap(&mut pending, &mut next);
        }
        let offsets = matched?;
        Some(std::array::from_fn(|i| {
            let a = offsets[i * 2];
            let b = offsets[i * 2 + 1];
            (a <= b && b != u32::MAX).then_some(a as usize..b as usize)
        }))
    }

    pub fn is_match(&self, url: &str) -> bool {
        if !url.is_ascii() {
            return false;
        }
        let text = url.as_bytes();
        let start = 1u128 << self.entry;
        let anchored = matches!(self.steps[self.entry as usize], Step::Start(_));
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
                    Step::Save(_, to) => pending |= 1u128 << to,
                    step => {
                        if let Some(to) = step.assertion(text, i) {
                            pending |= 1u128 << to;
                        }
                    }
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
    capturing: bool,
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
            Node::Group(child, Some(index)) if self.capturing && *index <= 9 => {
                let slot = *index as u8 * 2;
                let end = self.push(Step::Save(slot + 1, next))?;
                let start = self.compile(child, end)?;
                self.push(Step::Save(slot, start))
            }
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
            Node::Repeat {
                node,
                min,
                max,
                greedy,
            } => {
                let fork = |take, skip| {
                    if *greedy {
                        Step::Fork(take, skip)
                    } else {
                        Step::Fork(skip, take)
                    }
                };
                if *min > 1000 || max.is_some_and(|n| n > 1000) {
                    return Err(Syntax);
                }
                let mut required = *min;
                if let Some(max) = *max {
                    for _ in *min..max {
                        let take = self.compile(node, next)?;
                        next = self.push(fork(take, next))?;
                    }
                } else {
                    let loop_to = self.push(Step::Fork(next, next))?;
                    let body = self.compile(node, loop_to)?;
                    self.steps[loop_to as usize] = fork(body, next);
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
    fn address_captures_keep_the_first_matching_branch_and_prefer_greedy_paths() {
        for (expr, text, want) in [
            (r"(a|ab)(b?)", "abc", ["ab", "a", "b"]),
            (r"(ab|a)(b?)", "abc", ["ab", "ab", ""]),
            (r"(ab|a)(bc?)", "zabc", ["abc", "a", "bc"]),
            (r"(a{1,3}?)(a+)", "aaaa", ["aaaa", "a", "aaa"]),
            (r"(a+)(a+?)", "aaaa", ["aaaa", "aaa", "a"]),
            (
                r"(.*?/)(\w+)\b",
                "logs/INDEX/page",
                ["logs/INDEX", "logs/", "INDEX"],
            ),
            (r"^([a-z]*)(.*)$", "Ceri-99", ["Ceri-99", "Ceri", "-99"]),
            (
                r"(.*\?.*)%2Cvalue(.*)",
                "/x?y%2cvalue&k=2",
                ["/x?y%2cvalue&k=2", "/x?y", "&k=2"],
            ),
            (r"(x)?(ab)+", "abab", ["abab", "-", "ab"]),
            (r"(a*)*(b)", "aaab", ["aaab", "aaa", "b"]),
        ] {
            let re = NetworkRegex::compile_capturing(expr, false).unwrap();
            assert!(re.is_match(text));
            assert_eq!(re.capture_count(), 2);
            let ranges = re.capture_ranges(text).unwrap();
            let found: [&str; 3] =
                std::array::from_fn(|i| ranges[i].clone().map(|r| &text[r]).unwrap_or("-"));
            assert_eq!(found, want, "{expr}");
        }
        let re = NetworkRegex::compile_capturing("((a|aa)*)b", true).unwrap();
        assert_eq!(re.capture_ranges(&"a".repeat(16384)), None);
        assert!(re.capture_ranges("é").is_none());
    }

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
