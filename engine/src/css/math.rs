// math functions: what they come to, and how they are written back

use super::grammar::Place;
use super::{
    Length, LengthTerms, MOST_LENGTH, active_container_axes, ascii_lower,
    find_matching_paren_quote_aware, font_height, format_clean_number, grammar, layout_environment,
    line_height, read_viewport, string_length, zero_advance,
};
use crate::hashing::HashMap;
use std::borrow::Cow;
use std::cell::{Cell, OnceCell, RefCell};
use std::ops::Range;
use std::rc::Rc;

const MAX_MATH_DEPTH: usize = 100;

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub(crate) struct MathId(pub(crate) u32);

#[derive(Default)]
struct MathTable {
    entries: Vec<Rc<Calc>>,
    index: HashMap<String, u32>,
}

thread_local! {
    static MATH_EXPRS: RefCell<MathTable> = RefCell::new(MathTable::default());
}

const MATH_HAS_PERCENT_BIT: u32 = 0x8000_0000;

impl MathId {
    fn intern(calc: Calc) -> Self {
        let key = format!("{calc:?}");
        let flag = if calc.has_percent() {
            MATH_HAS_PERCENT_BIT
        } else {
            0
        };
        MATH_EXPRS.with(|table| {
            let mut table = table.borrow_mut();
            if let Some(&id) = table.index.get(&key) {
                return Self(id | flag);
            }
            let id = table.entries.len() as u32;
            table.entries.push(Rc::new(calc));
            table.index.insert(key, id);
            Self(id | flag)
        })
    }

    #[inline(always)]
    pub(crate) fn has_percent(self) -> bool {
        (self.0 & MATH_HAS_PERCENT_BIT) != 0
    }

    fn stored(self) -> Option<Rc<Calc>> {
        let index = (self.0 & !MATH_HAS_PERCENT_BIT) as usize;
        MATH_EXPRS.with(|table| table.borrow().entries.get(index).cloned())
    }

    pub(crate) fn resolve(self, containing: f32, font_size: f32) -> Option<f32> {
        let (containing, font_size) = (f64::from(containing), f64::from(font_size));
        let calc = self.stored()?;
        calc.find(Some(containing), Some(font_size)).map(finite)
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum RoundMode {
    Nearest,
    Up,
    Down,
    ToZero,
}

impl RoundMode {
    fn named(name: &str) -> Option<Self> {
        Some(match name {
            "nearest" => Self::Nearest,
            "up" => Self::Up,
            "down" => Self::Down,
            "to-zero" => Self::ToZero,
            _ => return None,
        })
    }

    // none for the one that goes without saying
    fn name(self) -> Option<&'static str> {
        Some(match self {
            Self::Nearest => return None,
            Self::Up => "up",
            Self::Down => "down",
            Self::ToZero => "to-zero",
        })
    }
}

// how often each kind of unit is multiplied into a quantity, as it is once in 1px * 1s / 1ms
#[derive(Clone, Copy, Debug)]
struct ValueKind {
    length: i8,
    percent: i8,
    angle: i8,
    time: i8,
    resolution: i8,
    // percentages were added to lengths in it, and so stand for lengths
    mixed: bool,
    // it holds a percentage, if only to take the sign of it
    shares: bool,
}

impl ValueKind {
    const NUMBER: Self = Self {
        length: 0,
        percent: 0,
        angle: 0,
        time: 0,
        resolution: 0,
        mixed: false,
        shares: false,
    };
    const LENGTH: Self = Self {
        length: 1,
        ..Self::NUMBER
    };
    const PERCENT: Self = Self {
        percent: 1,
        shares: true,
        ..Self::NUMBER
    };
    const ANGLE: Self = Self {
        angle: 1,
        ..Self::NUMBER
    };
    const TIME: Self = Self {
        time: 1,
        ..Self::NUMBER
    };
    const RESOLUTION: Self = Self {
        resolution: 1,
        ..Self::NUMBER
    };

    fn powers(self) -> [i8; 5] {
        [
            self.length,
            self.percent,
            self.angle,
            self.time,
            self.resolution,
        ]
    }

    fn is_number(self) -> bool {
        self.bits() == Some(grammar::NUMBER)
    }

    fn added(self, other: Self) -> Option<Self> {
        let (mixed, shares) = (self.mixed || other.mixed, self.shares || other.shares);
        if self.powers() == other.powers() {
            return Some(Self {
                mixed,
                shares,
                ..self
            });
        }
        let as_length = |kind: Self| Self {
            length: kind.length + kind.percent,
            percent: 0,
            mixed: true,
            shares,
            ..kind
        };
        let (one, two) = (as_length(self), as_length(other));
        (one.powers() == two.powers()).then_some(one)
    }

    fn multiplied(self, other: Self, times: i8) -> Option<Self> {
        let power = |mine: i8, theirs: i8| {
            let sum = mine.checked_add(theirs * times)?;
            (sum.abs() < 32).then_some(sum)
        };
        Some(Self {
            length: power(self.length, other.length)?,
            percent: power(self.percent, other.percent)?,
            angle: power(self.angle, other.angle)?,
            time: power(self.time, other.time)?,
            resolution: power(self.resolution, other.resolution)?,
            mixed: self.mixed || other.mixed,
            shares: self.shares || other.shares,
        })
    }

    // the bits a grammar compares, none for what is no value by itself. a percentage can be one of
    // a length, so divided by a length it is a number
    fn bits(self) -> Option<u8> {
        let [length, percent, others @ ..] = self.powers();
        Some(match (length + percent, others) {
            (0, [0, 0, 0]) => grammar::NUMBER,
            (1, [0, 0, 0]) if percent == 1 && !self.mixed => grammar::PERCENT,
            (1, [0, 0, 0]) if self.shares => grammar::LENGTH | grammar::PERCENT,
            (1, [0, 0, 0]) => grammar::LENGTH,
            (0, [1, 0, 0]) => grammar::ANGLE,
            (0, [0, 1, 0]) => grammar::TIME,
            (0, [0, 0, 1]) => grammar::RESOLUTION,
            _ => return None,
        })
    }

    // what a value of this kind is kept in once nothing in it is relative
    fn unit(self) -> Option<Unit> {
        Some(match self.bits()? {
            grammar::NUMBER => Unit::NUMBER,
            grammar::PERCENT => Unit::PERCENT,
            grammar::ANGLE => Unit::DEG,
            grammar::TIME => Unit::S,
            grammar::RESOLUTION => Unit::DPPX,
            _ => Unit::PX,
        })
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Measure {
    Number,
    Percent,
    Px,
    Deg,
    // kept in milliseconds and written in seconds
    Time,
    Dppx,
    Em,
    Ex,
    Cap,
    Ch,
    Lh,
    Rem,
    Rlh,
    Vw,
    Vh,
    Vmin,
    Vmax,
    Cqw,
    Cqh,
    Cqi,
    Cqb,
    Cqmin,
    Cqmax,
}

// the names stand in the order the values of a sum are written in
#[derive(Clone, Copy, Debug)]
struct Unit {
    name: &'static str,
    measure: Measure,
}

// with no browser interface that slides away the small, large and dynamic viewports are all the one
// viewport, and in horizontal writing the inline axis is its width
static RELATIVE_UNITS: [(&str, Measure); 39] = [
    ("em", Measure::Em),
    ("rem", Measure::Rem),
    ("vw", Measure::Vw),
    ("vh", Measure::Vh),
    ("ch", Measure::Ch),
    ("ex", Measure::Ex),
    ("cap", Measure::Cap),
    ("lh", Measure::Lh),
    ("rlh", Measure::Rlh),
    // the advance of a cjk water ideograph, an em in fonts without one
    ("ic", Measure::Em),
    ("ric", Measure::Rem),
    ("cqw", Measure::Cqw),
    ("cqh", Measure::Cqh),
    ("cqi", Measure::Cqi),
    ("cqb", Measure::Cqb),
    ("cqmin", Measure::Cqmin),
    ("cqmax", Measure::Cqmax),
    ("vmin", Measure::Vmin),
    ("vmax", Measure::Vmax),
    ("vi", Measure::Vw),
    ("vb", Measure::Vh),
    ("svw", Measure::Vw),
    ("svh", Measure::Vh),
    ("svmin", Measure::Vmin),
    ("svmax", Measure::Vmax),
    ("svi", Measure::Vw),
    ("svb", Measure::Vh),
    ("lvw", Measure::Vw),
    ("lvh", Measure::Vh),
    ("lvmin", Measure::Vmin),
    ("lvmax", Measure::Vmax),
    ("lvi", Measure::Vw),
    ("lvb", Measure::Vh),
    ("dvw", Measure::Vw),
    ("dvh", Measure::Vh),
    ("dvmin", Measure::Vmin),
    ("dvmax", Measure::Vmax),
    ("dvi", Measure::Vw),
    ("dvb", Measure::Vh),
];

impl Unit {
    const NUMBER: Self = Self {
        name: "",
        measure: Measure::Number,
    };
    const PERCENT: Self = Self {
        name: "%",
        measure: Measure::Percent,
    };
    const PX: Self = Self {
        name: "px",
        measure: Measure::Px,
    };
    const DEG: Self = Self {
        name: "deg",
        measure: Measure::Deg,
    };
    const S: Self = Self {
        name: "s",
        measure: Measure::Time,
    };
    const DPPX: Self = Self {
        name: "dppx",
        measure: Measure::Dppx,
    };

    // what a value with a name behind it is kept in, and how many of these one of them is
    fn named(name: &str) -> Option<(Self, f64)> {
        Some(match name {
            "" => (Self::NUMBER, 1.0),
            "%" => (Self::PERCENT, 1.0),
            "px" => (Self::PX, 1.0),
            "in" => (Self::PX, 96.0),
            "cm" => (Self::PX, 96.0 / 2.54),
            "mm" => (Self::PX, 96.0 / 25.4),
            "q" => (Self::PX, 96.0 / 101.6),
            "pt" => (Self::PX, 96.0 / 72.0),
            "pc" => (Self::PX, 16.0),
            "deg" => (Self::DEG, 1.0),
            "grad" => (Self::DEG, 0.9),
            "rad" => (Self::DEG, 180.0 / std::f64::consts::PI),
            "turn" => (Self::DEG, 360.0),
            "s" => (Self::S, 1000.0),
            "ms" => (Self::S, 1.0),
            "dppx" | "x" => (Self::DPPX, 1.0),
            "dpi" => (Self::DPPX, 1.0 / 96.0),
            "dpcm" => (Self::DPPX, 2.54 / 96.0),
            _ => {
                let &(name, measure) = RELATIVE_UNITS.iter().find(|(known, _)| *known == name)?;
                (Self { name, measure }, 1.0)
            }
        })
    }

    fn kind(self) -> ValueKind {
        match self.measure {
            Measure::Number => ValueKind::NUMBER,
            Measure::Percent => ValueKind::PERCENT,
            Measure::Deg => ValueKind::ANGLE,
            Measure::Time => ValueKind::TIME,
            Measure::Dppx => ValueKind::RESOLUTION,
            _ => ValueKind::LENGTH,
        }
    }

    // whether it is the same everywhere
    fn is_fixed(self) -> bool {
        matches!(
            self.measure,
            Measure::Number | Measure::Px | Measure::Deg | Measure::Time | Measure::Dppx
        )
    }

    // whether it is another length for another element of a page
    fn hangs_on_element(self) -> bool {
        use Measure::{Percent, Vh, Vmax, Vmin, Vw};
        !self.is_fixed() && !matches!(self.measure, Percent | Vw | Vh | Vmin | Vmax)
    }

    fn measured(self, value: f64, containing: Option<f64>, font_size: Option<f64>) -> Option<f64> {
        if self.is_fixed() {
            return Some(value);
        }
        if self.measure == Measure::Percent {
            return Some(value * containing? / 100.0);
        }
        let font_size = font_size?;
        let environment = layout_environment();
        let share = |of: f32| value * f64::from(of) / 100.0;
        let container = || active_container_axes(environment);
        Some(match self.measure {
            Measure::Em => value * font_size,
            Measure::Ex => value * f64::from(font_height(font_size as f32, false)),
            Measure::Cap => value * f64::from(font_height(font_size as f32, true)),
            Measure::Ch => value * f64::from(zero_advance(font_size as f32)),
            Measure::Lh => value * f64::from(line_height()),
            Measure::Rem => value * f64::from(environment.root_font_size),
            Measure::Rlh => value * f64::from(environment.root_line_height),
            Measure::Vw => share(read_viewport().width),
            Measure::Vh => share(read_viewport().height),
            Measure::Vmin => {
                let viewport = read_viewport();
                share(viewport.width.min(viewport.height))
            }
            Measure::Vmax => {
                let viewport = read_viewport();
                share(viewport.width.max(viewport.height))
            }
            Measure::Cqw => share(container().0),
            Measure::Cqh => share(container().1),
            Measure::Cqi => share(container().2),
            Measure::Cqb => share(container().3),
            Measure::Cqmin => share(container().2.min(container().3)),
            _ => share(container().2.max(container().3)),
        })
    }

    // a value as it is written in front of the unit
    fn shown(self, value: f64) -> f64 {
        match self.measure {
            Measure::Time => value / 1000.0,
            _ => value,
        }
    }

    fn text(self, value: f64, number: &dyn Fn(f64) -> String) -> String {
        number(self.shown(value)) + self.name
    }

    fn write(self, value: f64, text: &mut String, number: &dyn Fn(f64) -> String) {
        if value.is_finite() {
            text.push_str(&self.text(value, number));
            return;
        }
        text.push_str(match value {
            _ if value.is_nan() => "NaN",
            f64::INFINITY => "infinity",
            _ => "-infinity",
        });
        if self.measure != Measure::Number {
            text.push_str(" * 1");
            text.push_str(self.name);
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Function {
    Min,
    Max,
    Clamp,
    Round(RoundMode),
    Mod,
    Rem,
    Abs,
    Sign,
    Sin,
    Cos,
    Tan,
    Asin,
    Acos,
    Atan,
    Atan2,
    Pow,
    Sqrt,
    Hypot,
    Log,
    Exp,
    Progress,
}

static FUNCTIONS: [(&str, Function); 21] = [
    ("min", Function::Min),
    ("max", Function::Max),
    ("clamp", Function::Clamp),
    ("round", Function::Round(RoundMode::Nearest)),
    ("mod", Function::Mod),
    ("rem", Function::Rem),
    ("abs", Function::Abs),
    ("sign", Function::Sign),
    ("sin", Function::Sin),
    ("cos", Function::Cos),
    ("tan", Function::Tan),
    ("asin", Function::Asin),
    ("acos", Function::Acos),
    ("atan", Function::Atan),
    ("atan2", Function::Atan2),
    ("pow", Function::Pow),
    ("sqrt", Function::Sqrt),
    ("hypot", Function::Hypot),
    ("log", Function::Log),
    ("exp", Function::Exp),
    ("progress", Function::Progress),
];

impl Function {
    fn name(self) -> &'static str {
        let same = |known: &Self| match (self, *known) {
            (Self::Round(_), Self::Round(_)) => true,
            (one, other) => one == other,
        };
        let found = FUNCTIONS.iter().find(|(_, known)| same(known));
        found.map_or("", |(name, _)| name)
    }

    // whether it is written inside a calc() where it stands alone
    fn is_wrapped(self) -> bool {
        matches!(
            self,
            Self::Sin
                | Self::Cos
                | Self::Tan
                | Self::Asin
                | Self::Acos
                | Self::Atan
                | Self::Atan2
                | Self::Pow
                | Self::Sqrt
                | Self::Log
                | Self::Exp
        )
    }

    // what it gives for arguments of one kind, none for those it does not take
    fn kind(self, arguments: ValueKind, count: usize) -> Option<ValueKind> {
        let number = arguments.is_number();
        let a_number = ValueKind {
            mixed: arguments.mixed || arguments.length != 0 && arguments.percent != 0,
            shares: arguments.shares,
            ..ValueKind::NUMBER
        };
        let an_angle = ValueKind {
            angle: 1,
            ..a_number
        };
        let (taken, kind) = match self {
            Self::Min | Self::Max | Self::Hypot => (true, arguments),
            Self::Clamp => (count == 3, arguments),
            Self::Round(_) => (count == 2 || count == 1 && number, arguments),
            Self::Mod | Self::Rem => (count == 2, arguments),
            Self::Abs => (count == 1, arguments),
            Self::Sign => (count == 1, a_number),
            Self::Progress => (count == 3, a_number),
            Self::Sin | Self::Cos | Self::Tan => {
                let taken = number || arguments.bits() == Some(grammar::ANGLE);
                (count == 1 && taken, a_number)
            }
            Self::Asin | Self::Acos | Self::Atan => (count == 1 && number, an_angle),
            Self::Atan2 => (count == 2, an_angle),
            Self::Pow => (count == 2 && number, a_number),
            Self::Sqrt | Self::Exp => (count == 1 && number, a_number),
            Self::Log => (count <= 2 && number, a_number),
        };
        taken.then_some(kind)
    }

    fn of(self, arguments: &[f64]) -> f64 {
        // a negative zero is less than another
        let least = |one: f64, other: f64| match one.is_nan() || other.is_nan() {
            true => f64::NAN,
            false if one.total_cmp(&other).is_lt() => one,
            false => other,
        };
        let most = |one: f64, other: f64| match one.is_nan() || other.is_nan() {
            true => f64::NAN,
            false if one.total_cmp(&other).is_gt() => one,
            false => other,
        };
        let first = arguments[0];
        let second = || arguments[1];
        match self {
            Self::Min => arguments.iter().copied().fold(f64::INFINITY, least),
            Self::Max => arguments.iter().copied().fold(f64::NEG_INFINITY, most),
            Self::Clamp => most(first, least(second(), arguments[2])),
            Self::Round(mode) => eval_round(mode, first, arguments.get(1).copied().unwrap_or(1.0)),
            Self::Mod => eval_mod(first, second()),
            Self::Rem => eval_rem(first, second()),
            Self::Abs => first.abs(),
            Self::Sign if first > 0.0 => 1.0,
            Self::Sign if first < 0.0 => -1.0,
            Self::Sign => first,
            Self::Sin => clean_trig(first.sin()),
            Self::Cos => clean_trig(first.cos()),
            Self::Tan if first.cos().abs() < 1e-15 => f64::INFINITY.copysign(first.sin()),
            Self::Tan => clean_trig(first.tan()),
            Self::Asin => first.asin().to_degrees(),
            Self::Acos => first.acos().to_degrees(),
            Self::Atan => first.atan().to_degrees(),
            Self::Atan2 => first.atan2(second()).to_degrees(),
            // neither of these is one where only the exponent says so
            Self::Pow if second().is_nan() || first.abs() == 1.0 && second().is_infinite() => {
                f64::NAN
            }
            Self::Pow if first.is_nan() => f64::NAN,
            Self::Pow => first.powf(second()),
            Self::Sqrt => first.sqrt(),
            Self::Hypot if arguments.iter().any(|side| side.is_nan()) => f64::NAN,
            Self::Hypot => arguments.iter().fold(0.0, |sum, side| side.hypot(sum)),
            Self::Log => match arguments.get(1) {
                Some(1.0) => f64::NAN,
                Some(base) => first.ln() / base.ln(),
                None => first.ln(),
            },
            Self::Exp => first.exp(),
            Self::Progress => {
                let share = (first - second()) / (arguments[2] - second());
                most(0.0, least(share, 1.0))
            }
        }
    }
}

// a calculation, worked out as far as it can be without what is around it
#[derive(Clone, Debug)]
pub(crate) struct Calc {
    kind: ValueKind,
    node: Node,
}

// a term of a sum and whether it is taken away, or a factor and whether it divides
type Part = (Calc, bool);

#[derive(Clone, Debug)]
enum Node {
    Value(f64, Unit),
    // no two values of one unit among them
    Sum(Vec<Part>),
    // at most one value, ahead of the rest
    Product(Vec<Part>),
    Call(Function, Vec<Calc>),
    // a channel of the color a relative one starts from
    Channel(&'static str),
    // a quantity multiplied or divided by another, and what is done with that, kept as written
    Pair(char, Box<(Calc, Calc)>),
}

impl Calc {
    fn value(value: f64, unit: Unit) -> Self {
        Self {
            kind: unit.kind(),
            node: Node::Value(value, unit),
        }
    }

    fn plain(&self) -> Option<(f64, Unit)> {
        match self.node {
            Node::Value(value, unit) => Some((value, unit)),
            _ => None,
        }
    }

    fn number(&self) -> Option<f64> {
        let (value, unit) = self.plain()?;
        (unit.measure == Measure::Number).then_some(value)
    }

    fn is_pair(&self) -> bool {
        matches!(self.node, Node::Pair(..))
    }

    fn pair(kind: ValueKind, operator: char, one: Self, other: Self) -> Self {
        Self {
            kind,
            node: Node::Pair(operator, Box::new((one, other))),
        }
    }

    fn plus(self, other: Self, taken: bool) -> Option<Self> {
        let kind = self.kind.added(other.kind)?;
        if self.is_pair() || other.is_pair() {
            return Some(Self::pair(kind, if taken { '-' } else { '+' }, self, other));
        }
        let parts = |calc: Self| match calc.node {
            Node::Sum(parts) => parts,
            _ => vec![(calc, false)],
        };
        let mut sum = parts(self);
        for (part, subtracted) in parts(other) {
            let Some((value, unit)) = part.plain() else {
                sum.push((part, subtracted != taken));
                continue;
            };
            let value = if taken { -value } else { value };
            let held = sum.iter_mut().find_map(|(held, _)| match &mut held.node {
                Node::Value(held, of) if of.name == unit.name => Some(held),
                _ => None,
            });
            match held {
                Some(held) => *held += value,
                None => sum.push((Self::value(value, unit), false)),
            }
        }
        match sum.len() {
            1 => sum.pop().map(|(part, _)| part),
            _ => Some(Self {
                kind,
                node: Node::Sum(sum),
            }),
        }
    }

    fn times(self, other: Self, divides: bool) -> Option<Self> {
        let kind = (self.kind).multiplied(other.kind, if divides { -1 } else { 1 })?;
        let quantities = !other.kind.is_number() && (divides || !self.kind.is_number());
        if quantities || self.is_pair() || other.is_pair() {
            let divisor = other.number().filter(|number| divides && *number != 0.0);
            return Some(match divisor {
                Some(number) => {
                    let share = Self::value(1.0 / number, Unit::NUMBER);
                    Self::pair(kind, '*', self, share)
                }
                None => Self::pair(kind, if divides { '/' } else { '*' }, self, other),
            });
        }
        if let Some(number) = other.number() {
            return Some(self.scaled(number, divides));
        }
        if let Some(number) = self.number().filter(|_| !divides) {
            return Some(other.scaled(number, false));
        }
        let mut parts = self.factors();
        match other.node {
            // one over one over something is that
            Node::Product(turned) if divides && matches!(turned[..], [(_, true)]) => {
                parts.extend(turned.into_iter().map(|(part, _)| (part, false)));
            }
            Node::Product(factors) if !divides => parts.extend(factors),
            _ => parts.push((other, divides)),
        }
        Some(Self::product(kind, parts))
    }

    fn factors(self) -> Vec<Part> {
        match self.node {
            Node::Product(parts) => parts,
            _ => vec![(self, false)],
        }
    }

    // multiplied or divided by a number, which reaches into a sum of two values and no more
    fn scaled(mut self, number: f64, divides: bool) -> Self {
        let scaled = |value: f64| match divides {
            true => value / number,
            false => value * number,
        };
        let plain = |(part, _): &Part| part.plain().is_some();
        match &mut self.node {
            Node::Value(value, _) => *value = scaled(*value),
            Node::Sum(parts) if parts.len() == 2 && parts.iter().all(plain) => {
                for (part, _) in parts {
                    if let Node::Value(value, _) = &mut part.node {
                        *value = scaled(*value);
                    }
                }
            }
            _ => {
                let kind = self.kind;
                let mut parts = self.factors();
                // nothing stands for what a zero divides
                parts.push(match divides && number == 0.0 {
                    true => (Self::value(0.0, Unit::NUMBER), true),
                    false => (Self::value(scaled(1.0), Unit::NUMBER), false),
                });
                return Self::product(kind, parts);
            }
        }
        self
    }

    fn product(kind: ValueKind, parts: Vec<Part>) -> Self {
        let mut held: Option<(f64, Unit)> = None;
        let mut rest = Vec::with_capacity(parts.len());
        for (part, divides) in parts {
            match (part.plain().filter(|_| !divides), held) {
                (None, _) => rest.push((part, divides)),
                (value, None) => held = value,
                (Some((value, unit)), Some((number, of))) => {
                    let unit = match of.measure {
                        Measure::Number => unit,
                        _ => of,
                    };
                    held = Some((number * value, unit));
                }
            }
        }
        // a factor of one says nothing
        if let Some((value, unit)) = held
            && (value != 1.0 || unit.measure != Measure::Number)
        {
            rest.insert(0, (Self::value(value, unit), false));
        }
        match rest[..] {
            [(_, false)] => rest.remove(0).0,
            _ => Self {
                kind,
                node: Node::Product(rest),
            },
        }
    }

    #[cfg_attr(debug_assertions, inline(never))]
    fn call(function: Function, mut arguments: Vec<Self>) -> Option<Self> {
        let mut kind = arguments.first()?.kind;
        let first = kind.bits();
        for argument in &arguments {
            // products and the like are for calc alone
            let bits = argument.kind.bits()?;
            if matches!(function, Function::Atan2 | Function::Progress) && Some(bits) != first {
                return None;
            }
            kind = kind.added(argument.kind)?;
        }
        let kind = function.kind(kind, arguments.len())?;
        match function {
            Function::Min | Function::Max if arguments.len() == 1 => return arguments.pop(),
            // a step of one goes without saying
            Function::Round(_) if arguments.get(1).and_then(Self::number) == Some(1.0) => {
                arguments.pop();
            }
            _ => {}
        }
        // how far one value is between two others of its unit hangs on nothing either
        let alike = function == Function::Progress
            && arguments.iter().all(|argument| {
                let units = [argument, &arguments[0]].map(|calc| Some(calc.plain()?.1.name));
                units[0].is_some() && units[0] == units[1]
            });
        let fixed = |argument: &Self| {
            let (value, unit) = argument.plain()?;
            (alike || unit.is_fixed()).then_some(value)
        };
        Some(match Self::called(function, &arguments, fixed) {
            Some(value) => Self::value(value, kind.unit()?),
            None => Self {
                kind,
                node: Node::Call(function, arguments),
            },
        })
    }

    fn called(
        function: Function,
        arguments: &[Self],
        find: impl Fn(&Self) -> Option<f64>,
    ) -> Option<f64> {
        let mut few = [0.0; 4];
        let mut many = Vec::new();
        let values = match few.get_mut(..arguments.len()) {
            Some(values) => values,
            None => {
                many.resize(arguments.len(), 0.0);
                many.as_mut_slice()
            }
        };
        for (value, argument) in values.iter_mut().zip(arguments) {
            *value = find(argument)?;
        }
        if matches!(function, Function::Sin | Function::Cos | Function::Tan)
            && !arguments[0].kind.is_number()
        {
            values[0] = values[0].to_radians();
        }
        Some(function.of(values))
    }

    // what it comes to, none where that hangs on a percentage or a relative length and nothing says
    // what those are of
    fn find(&self, containing: Option<f64>, font_size: Option<f64>) -> Option<f64> {
        let find = |calc: &Self| calc.find(containing, font_size);
        match &self.node {
            Node::Value(value, unit) => unit.measured(*value, containing, font_size),
            // a negative zero leaves the sign of a zero added to it
            Node::Sum(parts) => parts.iter().try_fold(-0.0, |sum, (part, taken)| {
                let value = find(part)?;
                Some(if *taken { sum - value } else { sum + value })
            }),
            Node::Product(parts) => parts.iter().try_fold(1.0, |product, (part, divides)| {
                let value = find(part)?;
                Some(match divides {
                    true => product / value,
                    false => product * value,
                })
            }),
            Node::Call(function, arguments) => Self::called(*function, arguments, find),
            Node::Channel(_) => None,
            Node::Pair(operator, sides) => {
                let (one, other) = &**sides;
                // how many times a value goes into another of its unit hangs on nothing
                if let ('/', Some((value, unit)), Some((divisor, of))) =
                    (*operator, one.plain(), other.plain())
                    && unit.name == of.name
                {
                    return Some(value / divisor);
                }
                let (one, other) = (find(one)?, find(other)?);
                Some(match operator {
                    '+' => one + other,
                    '-' => one - other,
                    '*' => one * other,
                    _ => one / other,
                })
            }
        }
    }

    fn holds(&self, such: &dyn Fn(f64, Unit) -> bool) -> bool {
        match &self.node {
            Node::Value(value, unit) => such(*value, *unit),
            Node::Sum(parts) | Node::Product(parts) => {
                parts.iter().any(|(part, _)| part.holds(such))
            }
            Node::Call(_, arguments) => arguments.iter().any(|argument| argument.holds(such)),
            Node::Channel(_) => false,
            Node::Pair(_, sides) => sides.0.holds(such) || sides.1.holds(such),
        }
    }

    fn has_percent(&self) -> bool {
        self.holds(&|value, unit| unit.measure == Measure::Percent && value != 0.0)
    }

    // with its lengths in pixels, which leaves only what hangs on a percentage to be worked out
    fn computed(&self, font_size: f64) -> Option<Self> {
        if let Some(unit) = self.kind.unit()
            && let Some(value) = self.find(None, Some(font_size))
        {
            return Some(Self::value(value, unit));
        }
        let computed = |calc: &Self| calc.computed(font_size);
        match &self.node {
            Node::Value(..) | Node::Channel(_) => Some(self.clone()),
            Node::Sum(parts) => {
                let (first, _) = parts.first()?;
                parts[1..]
                    .iter()
                    .try_fold(computed(first)?, |sum, (part, taken)| {
                        sum.plus(computed(part)?, *taken)
                    })
            }
            Node::Product(parts) => {
                let one = Self::value(1.0, Unit::NUMBER);
                parts.iter().try_fold(one, |product, (part, divides)| {
                    product.times(computed(part)?, *divides)
                })
            }
            Node::Call(function, arguments) => Self::call(
                *function,
                arguments.iter().map(computed).collect::<Option<_>>()?,
            ),
            Node::Pair(operator, sides) => {
                let (one, other) = (computed(&sides.0)?, computed(&sides.1)?);
                match operator {
                    '+' | '-' => one.plus(other, *operator == '-'),
                    _ => one.times(other, *operator == '/'),
                }
            }
        }
    }

    // a percentage that no pixels are added to is one by itself
    fn shortened(mut self) -> Self {
        if let Node::Sum(parts) = &mut self.node
            && let [(one, _), (other, _)] = &parts[..]
            && let (Some((one, of)), Some((other, and))) = (one.plain(), other.plain())
        {
            let percent = match (of.measure, and.measure) {
                (Measure::Percent, Measure::Px) if other == 0.0 => 0,
                (Measure::Px, Measure::Percent) if one == 0.0 => 1,
                _ => return self,
            };
            return parts.swap_remove(percent).0;
        }
        self
    }

    // as cssom gives it back
    fn text(&self, number: &dyn Fn(f64) -> String) -> String {
        let mut text = String::new();
        match &self.node {
            Node::Call(function, _) if !function.is_wrapped() => {
                self.write(&mut text, true, number)
            }
            _ => {
                text.push_str("calc(");
                self.write(&mut text, true, number);
                text.push(')');
            }
        }
        text
    }

    fn write(&self, text: &mut String, bare: bool, number: &dyn Fn(f64) -> String) {
        match &self.node {
            Node::Value(value, unit) => unit.write(*value, text, number),
            Node::Channel(name) => text.push_str(name),
            Node::Call(function, arguments) => {
                text.push_str(function.name());
                text.push('(');
                if let Function::Round(mode) = function
                    && let Some(mode) = mode.name()
                {
                    text.push_str(mode);
                    text.push_str(", ");
                }
                for (index, argument) in arguments.iter().enumerate() {
                    if index > 0 {
                        text.push_str(", ");
                    }
                    argument.write(text, true, number);
                }
                text.push(')');
            }
            _ if !bare => {
                text.push('(');
                self.write(text, true, number);
                text.push(')');
            }
            Node::Sum(parts) => {
                let mut parts: Vec<_> = parts.iter().collect();
                // a value ahead of what is none, and those in the order of their units
                parts.sort_by_key(|(part, _)| match part.plain() {
                    Some((_, unit)) => (false, unit.name),
                    None => (true, ""),
                });
                for (index, (part, taken)) in parts.into_iter().enumerate() {
                    match part.plain() {
                        Some((value, unit)) if index > 0 => {
                            let negative = value.is_sign_negative();
                            text.push_str(if negative { " - " } else { " + " });
                            unit.write(value.abs(), text, number);
                        }
                        _ => {
                            if index > 0 {
                                text.push_str(if *taken { " - " } else { " + " });
                            }
                            part.write(text, false, number);
                        }
                    }
                }
            }
            Node::Product(parts) => {
                for (index, (part, divides)) in parts.iter().enumerate() {
                    match (index, divides) {
                        (0, false) => part.write(text, false, number),
                        (0, true) => {
                            let alone = parts.len() == 1;
                            text.push_str(if alone { "1 / " } else { "(1 / " });
                            part.write(text, false, number);
                            text.push_str(if alone { "" } else { ")" });
                        }
                        _ => {
                            text.push_str(if *divides { " / " } else { " * " });
                            part.write(text, false, number);
                        }
                    }
                }
            }
            Node::Pair(operator, sides) => {
                sides.0.write(text, false, number);
                text.push(' ');
                text.push(*operator);
                text.push(' ');
                sides.1.write(text, false, number);
            }
        }
    }
}

#[inline]
pub(crate) fn clean_trig(v: f64) -> f64 {
    if v.abs() < 1e-14 {
        0.0
    } else if (v - 1.0).abs() < 1e-14 {
        1.0
    } else if (v + 1.0).abs() < 1e-14 {
        -1.0
    } else {
        v
    }
}

// css values 4 stepped rounding with nearest ties broken toward positive infinity
pub(crate) fn eval_round(mode: RoundMode, a: f64, b: f64) -> f64 {
    if a.is_nan() || b.is_nan() || b == 0.0 || (a.is_infinite() && b.is_infinite()) {
        return f64::NAN;
    }
    if a.is_infinite() {
        return a;
    }
    if b.is_infinite() {
        return match mode {
            RoundMode::Nearest | RoundMode::ToZero => {
                if a.is_sign_negative() {
                    -0.0
                } else {
                    0.0
                }
            }
            RoundMode::Up => {
                if a > 0.0 {
                    f64::INFINITY
                } else if a == 0.0 {
                    a
                } else {
                    -0.0
                }
            }
            RoundMode::Down => {
                if a < 0.0 {
                    f64::NEG_INFINITY
                } else if a == 0.0 {
                    a
                } else {
                    0.0
                }
            }
        };
    }
    let step = b.abs();
    let q = a / step;
    let out = match mode {
        RoundMode::Nearest => (q + 0.5).floor() * step,
        RoundMode::Up => q.ceil() * step,
        RoundMode::Down => q.floor() * step,
        RoundMode::ToZero => q.trunc() * step,
    };
    if out == 0.0 { 0.0_f64.copysign(a) } else { out }
}

// css values 4 floored modulus keeping the sign of the divisor
pub(crate) fn eval_mod(a: f64, b: f64) -> f64 {
    if a.is_nan() || b.is_nan() || b == 0.0 || a.is_infinite() {
        return f64::NAN;
    }
    if b.is_infinite() {
        return if a.is_sign_negative() == b.is_sign_negative() {
            a
        } else {
            f64::NAN
        };
    }
    let r = a - b * (a / b).floor();
    if r == 0.0 { 0.0_f64.copysign(b) } else { r }
}

// css values 4 truncated remainder keeping the sign of the dividend
pub(crate) fn eval_rem(a: f64, b: f64) -> f64 {
    if a.is_nan() || b.is_nan() || b == 0.0 || a.is_infinite() {
        return f64::NAN;
    }
    if b.is_infinite() {
        return a;
    }
    a % b
}

// what a name in a calculation that is no constant stands for
#[derive(Clone, Copy)]
enum Names<'a> {
    Nothing,
    // the channels of a color, by name or with what they are
    Channels,
    Known(&'a [(&'static str, f64)]),
}

static CHANNELS: [&str; 13] = [
    "r", "g", "b", "h", "s", "l", "w", "a", "c", "x", "y", "z", "alpha",
];

struct Parser<'a> {
    src: &'a str,
    pos: usize,
    depth: usize,
    names: Names<'a>,
}

impl<'a> Parser<'a> {
    fn new(src: &'a str, names: Names<'a>) -> Self {
        Self {
            src,
            pos: 0,
            depth: 0,
            names,
        }
    }

    // one value, with nothing behind it. no percentage is one of an angle or a time
    fn whole(mut self) -> Option<Calc> {
        let calc = self.parse_primary()?;
        self.skip_ws();
        let length = grammar::NUMBER | grammar::PERCENT | grammar::LENGTH;
        let of_nothing = calc.kind.shares && calc.kind.bits()? & length == 0;
        (self.pos == self.src.len() && !of_nothing).then_some(calc)
    }

    fn skip_ws(&mut self) -> bool {
        let start = self.pos;
        let b = self.src.as_bytes();
        while self.pos < b.len() && b[self.pos].is_ascii_whitespace() {
            self.pos += 1;
        }
        self.pos > start
    }

    fn peek(&mut self) -> Option<u8> {
        self.skip_ws();
        self.src.as_bytes().get(self.pos).copied()
    }

    fn parse_expr(&mut self) -> Option<Calc> {
        if self.depth >= MAX_MATH_DEPTH {
            return None;
        }
        self.depth += 1;
        let res = self.parse_expr_inner();
        self.depth -= 1;
        res
    }

    fn parse_expr_inner(&mut self) -> Option<Calc> {
        let mut left = self.parse_term()?;
        loop {
            let ws_before = self.skip_ws();
            let b = self.src.as_bytes();
            let Some(&op @ (b'+' | b'-')) = b.get(self.pos) else {
                break;
            };
            let ws_after = b.get(self.pos + 1).is_some_and(u8::is_ascii_whitespace);
            // css values 4 requires whitespace around binary + and -
            if !ws_before || !ws_after {
                return None;
            }
            self.pos += 1;
            left = left.plus(self.parse_term()?, op == b'-')?;
        }
        Some(left)
    }

    fn parse_term(&mut self) -> Option<Calc> {
        let mut left = self.parse_primary()?;
        loop {
            // restore pos on miss so parse_expr_inner still sees whitespace before + and -
            let saved = self.pos;
            let Some(op @ (b'*' | b'/')) = self.peek() else {
                self.pos = saved;
                break;
            };
            self.pos += 1;
            left = left.times(self.parse_primary()?, op == b'/')?;
        }
        Some(left)
    }

    // the end of the text closes what is still open
    fn close(&mut self) -> Option<()> {
        match self.peek() {
            Some(b')') => self.pos += 1,
            Some(_) => return None,
            None => {}
        }
        Some(())
    }

    fn parse_primary(&mut self) -> Option<Calc> {
        if self.peek()? == b'(' {
            self.pos += 1;
            let inner = self.parse_expr()?;
            self.close()?;
            return Some(inner);
        }
        let rest = &self.src.as_bytes()[self.pos..];
        let digits = grammar::number_length(rest);
        if digits > 0 {
            return self.parse_number_or_dim(digits);
        }
        let word = grammar::word_length(rest);
        let name = ascii_lower(self.src.get(self.pos..self.pos + word)?);
        self.pos += word;
        if self.src.as_bytes().get(self.pos) == Some(&b'(') {
            self.pos += 1;
            return self.parse_fn(&name);
        }
        let number = match name.as_ref() {
            "pi" => std::f64::consts::PI,
            "e" => std::f64::consts::E,
            "infinity" => f64::INFINITY,
            "-infinity" => f64::NEG_INFINITY,
            "nan" => f64::NAN,
            name => match self.names {
                Names::Nothing => return None,
                Names::Known(known) => known.iter().find(|(known, _)| *known == name)?.1,
                Names::Channels => {
                    let channel = CHANNELS.iter().find(|channel| **channel == name)?;
                    return Some(Calc {
                        kind: ValueKind::NUMBER,
                        node: Node::Channel(channel),
                    });
                }
            },
        };
        Some(Calc::value(number, Unit::NUMBER))
    }

    fn parse_number_or_dim(&mut self, digits: usize) -> Option<Calc> {
        let rest = &self.src[self.pos..];
        let number = rest[..digits].parse::<f64>().ok()?;
        let name = match rest.as_bytes().get(digits) {
            Some(b'%') => 1,
            _ => grammar::word_length(&rest.as_bytes()[digits..]),
        };
        self.pos += digits + name;
        let (unit, each) = Unit::named(&ascii_lower(rest.get(digits..digits + name)?))?;
        Some(Calc::value(number * each, unit))
    }

    #[cfg_attr(debug_assertions, inline(never))]
    fn parse_fn(&mut self, name: &str) -> Option<Calc> {
        if matches!(name, "calc" | "-webkit-calc") {
            let inner = self.parse_expr()?;
            self.close()?;
            return Some(inner);
        }
        let &(_, mut function) = FUNCTIONS.iter().find(|(known, _)| *known == name)?;
        if function == Function::Clamp {
            return self.parse_clamp();
        }
        if let Function::Round(mode) = &mut function {
            self.skip_ws();
            let rest = &self.src[self.pos..];
            let word = rest.get(..grammar::word_length(rest.as_bytes()))?;
            if let Some(named) = RoundMode::named(&ascii_lower(word)) {
                *mode = named;
                self.pos += word.len();
                if self.peek() != Some(b',') {
                    return None;
                }
                self.pos += 1;
            }
        }
        let mut arguments = vec![self.parse_expr()?];
        while self.peek() == Some(b',') {
            self.pos += 1;
            arguments.push(self.parse_expr()?);
        }
        self.close()?;
        Calc::call(function, arguments)
    }

    // a bound may be left out by the word none, which leaves a min() or a max()
    #[cfg_attr(debug_assertions, inline(never))]
    fn parse_clamp(&mut self) -> Option<Calc> {
        let mut parts = Vec::with_capacity(3);
        for end in [Some(b','), Some(b','), None] {
            self.skip_ws();
            let rest = &self.src.as_bytes()[self.pos..];
            let word = grammar::word_length(rest);
            parts.push(if rest[..word].eq_ignore_ascii_case(b"none") {
                self.pos += word;
                None
            } else {
                Some(self.parse_expr()?)
            });
            if end.is_some() {
                if self.peek() != end {
                    return None;
                }
                self.pos += 1;
            }
        }
        self.close()?;
        let (high, value, low) = (parts.pop()?, parts.pop()??, parts.pop()?);
        match (low, high) {
            (Some(low), Some(high)) => Calc::call(Function::Clamp, vec![low, value, high]),
            (None, Some(high)) => Calc::call(Function::Min, vec![value, high]),
            (Some(low), None) => Calc::call(Function::Max, vec![low, value]),
            (None, None) => value.kind.bits().map(|_| value),
        }
    }
}

pub(crate) fn starts_with_math_fn(s: &str) -> bool {
    let s = s.trim_start();
    s.find('(').is_some_and(|open| is_function(&s[..open]))
}

pub(crate) fn is_function(name: &str) -> bool {
    let known = |known: &str| name.eq_ignore_ascii_case(known);
    known("calc") || known("-webkit-calc") || FUNCTIONS.iter().any(|(name, _)| known(name))
}

#[cfg_attr(debug_assertions, inline(never))]
fn parse_top_math_fn(value: &str) -> Option<Calc> {
    let trimmed = value.trim();
    if !starts_with_math_fn(trimmed) {
        return None;
    }
    Parser::new(trimmed, Names::Nothing).whole()
}

// a page may divide by zero or ask for infinity, as a fully round corner does
fn finite(value: f64) -> f32 {
    if value.is_nan() {
        0.0
    } else {
        value.clamp(-f64::from(MOST_LENGTH), f64::from(MOST_LENGTH)) as f32
    }
}

#[cfg_attr(debug_assertions, inline(never))]
pub(crate) fn eval_length(value: &str) -> Option<Length> {
    let calc = parse_top_math_fn(value)?;
    if calc.kind.bits()? & !(grammar::LENGTH | grammar::PERCENT) != 0 {
        return None;
    }
    if let Some(px) = calc.find(None, None) {
        return Some(Length::Px(finite(px)));
    }
    let length = calc.plain().and_then(|(value, unit)| {
        let value = finite(value);
        Some(match unit.measure {
            Measure::Percent => Length::percent(value),
            Measure::Em => Length::em(value),
            Measure::Rem => Length::Rem(value),
            Measure::Vw => Length::Vw(value),
            Measure::Vh => Length::Vh(value),
            Measure::Ch => Length::Ch(value),
            Measure::Cqw => Length::Cqw(value),
            Measure::Cqh => Length::Cqh(value),
            Measure::Cqi => Length::Cqi(value),
            Measure::Cqb => Length::Cqb(value),
            Measure::Cqmin => Length::Cqmin(value),
            Measure::Cqmax => Length::Cqmax(value),
            _ => return None,
        })
    });
    Some(length.unwrap_or_else(|| Length::Math(MathId::intern(calc))))
}

// what a function of one kind comes to where that hangs on nothing around it
fn eval(value: &str, kind: u8) -> Option<f64> {
    let calc = parse_top_math_fn(value)?;
    (calc.kind.bits()? == kind)
        .then(|| calc.find(None, None))
        .flatten()
}

#[cfg_attr(debug_assertions, inline(never))]
pub(crate) fn eval_number(value: &str) -> Option<f32> {
    let trimmed = value.trim();
    let number = match trimmed.parse::<f32>() {
        Ok(number) => number,
        Err(_) => eval(trimmed, grammar::NUMBER)? as f32,
    };
    number.is_finite().then_some(number)
}

#[cfg_attr(debug_assertions, inline(never))]
pub(crate) fn eval_integer(value: &str) -> Option<i32> {
    let trimmed = value.trim();
    if let Ok(v) = trimmed.parse::<i32>() {
        return Some(v);
    }
    let digits = trimmed.strip_prefix(['+', '-']).unwrap_or(trimmed);
    if !digits.is_empty() && digits.bytes().all(|c| c.is_ascii_digit()) {
        return Some(if trimmed.starts_with('-') {
            i32::MIN
        } else {
            i32::MAX
        });
    }
    let number = eval(trimmed, grammar::NUMBER)?;
    // the integer cast clamps infinities to the endpoints and maps nan to zero
    Some(eval_round(RoundMode::Nearest, number, 1.0) as i32)
}

#[cfg_attr(debug_assertions, inline(never))]
pub(crate) fn eval_percentage(value: &str) -> Option<f32> {
    let trimmed = value.trim();
    let percent = match trimmed.strip_suffix('%') {
        Some(raw) => raw.trim().parse::<f32>().ok()?,
        None => {
            let calc = parse_top_math_fn(trimmed)?;
            if calc.kind.bits()? != grammar::PERCENT {
                return None;
            }
            calc.find(Some(100.0), None)? as f32
        }
    };
    percent.is_finite().then_some(percent)
}

#[cfg_attr(debug_assertions, inline(never))]
pub(crate) fn eval_angle_deg(value: &str) -> Option<f32> {
    let degrees = eval(value, grammar::ANGLE)? as f32;
    degrees.is_finite().then_some(degrees)
}

pub(crate) fn eval_angle_rad(value: &str) -> Option<f32> {
    eval_angle_deg(value).map(f32::to_radians)
}

// in milliseconds
#[cfg_attr(debug_assertions, inline(never))]
pub(crate) fn eval_time(value: &str) -> Option<f64> {
    eval(value, grammar::TIME).filter(|time| time.is_finite())
}

// in device pixels to one of css
pub(super) fn eval_resolution(value: &str) -> Option<f32> {
    eval(value, grammar::RESOLUTION).map(|resolution| finite(resolution).max(0.0))
}

// a channel of a color: a number, in which those of another color may be named, a share of a whole
// or, where that is taken, an angle in degrees
pub(super) fn eval_channel(
    value: &str,
    channels: &[(&'static str, f64)],
    whole: Option<f64>,
    angles: bool,
) -> Option<f64> {
    let calc = Parser::new(value, Names::Known(channels)).whole()?;
    let value = calc.find(Some(100.0), Some(16.0))?;
    let value = match calc.kind.bits()? {
        grammar::NUMBER => value,
        grammar::PERCENT => value / 100.0 * whole?,
        grammar::ANGLE if angles => value,
        _ => return None,
    };
    let value = if value.is_nan() { 0.0 } else { value };
    Some(value.clamp(-MOST_CHANNEL, MOST_CHANNEL))
}

// far outside any range of colors, and yet not too far to be converted to another space
const MOST_CHANNEL: f64 = 1e6;

// whether a word is a number, or math that comes to one
pub(crate) fn is_number(word: &str) -> bool {
    word.parse::<f64>().is_ok() || kind_of(word) == Some(grammar::NUMBER)
}

// what a function comes to, as the bits a grammar compares
pub(super) fn kind_of(value: &str) -> Option<u8> {
    parse_top_math_fn(value)?.kind.bits()
}

// the next math function in a value from a byte on, not looking into the functions it finds
fn next_function(value: &str, from: usize) -> Option<Range<usize>> {
    let bytes = value.as_bytes();
    let mut at = from;
    while let Some(&byte) = bytes.get(at) {
        match byte {
            b'"' | b'\'' => at += string_length(&bytes[at..]),
            b'(' => {
                let in_name = |byte: &&u8| byte.is_ascii_alphanumeric() || **byte == b'-';
                let name = bytes[from..at].iter().rev().take_while(in_name).count();
                let start = at - name;
                let name = &value[start..at];
                let end = || {
                    let close = find_matching_paren_quote_aware(bytes, at);
                    close.map_or(bytes.len(), |close| close + 1)
                };
                if is_function(name) {
                    return Some(start..end());
                }
                at = if name.eq_ignore_ascii_case("url") {
                    end()
                } else {
                    at + 1
                };
            }
            _ => at += 1,
        }
    }
    None
}

pub(super) fn holds_function(value: &str) -> bool {
    value.contains('(') && next_function(value, 0).is_some()
}

// a value with its math functions written anew, none where all of them stay as they are
fn rewritten(value: &str, write: &dyn Fn(Range<usize>, Calc) -> Option<String>) -> Option<String> {
    let mut text = String::new();
    let (mut done, mut at) = (0, 0);
    while let Some(function) = next_function(value, at) {
        at = function.end;
        let calc = parse_top_math_fn(&value[function.clone()]);
        if let Some(new) = calc.and_then(|calc| write(function.clone(), calc)) {
            text.push_str(&value[done..function.start]);
            text.push_str(&new);
            done = function.end;
        }
    }
    (done > 0).then(|| text + &value[done..])
}

// a value with what its math comes to in place of it, none where that hangs on what is around it
pub(crate) fn fixed(value: &str) -> Option<Cow<'_, str>> {
    let hangs = Cell::new(false);
    let fix = |_: Range<usize>, calc: Calc| {
        let found = calc.find(Some(100.0), None).zip(calc.kind.unit());
        hangs.set(hangs.get() || found.is_none());
        let (value, unit) = found?;
        Some(unit.text(fitted(value, unit, None), &|value| value.to_string()))
    };
    let text = rewritten(value, &fix);
    (!hangs.get()).then(|| text.map_or(Cow::Borrowed(value), Cow::Owned))
}

// a function as cssom gives it back, which may name channels where it is one of a color itself
pub(crate) fn written(
    function: &str,
    channel: bool,
    number: &dyn Fn(f64) -> String,
) -> Option<String> {
    let names = match channel {
        true => Names::Channels,
        false => Names::Nothing,
    };
    Some(Parser::new(function, names).whole()?.text(number))
}

// a declared value with what math comes to in its place, in the range that place has: a number, a
// time or an angle whatever goes into it, and a length as far as it can be told before layout
pub(super) fn settled<'a>(
    property: &str,
    value: Cow<'a, str>,
    font_size: &dyn Fn() -> f32,
) -> Cow<'a, str> {
    if !value.contains('(') {
        return value;
    }
    let places = OnceCell::new();
    let number = |value: f64| value.to_string();
    let settle = |function: Range<usize>, calc: Calc| {
        let places = || {
            let places: &Option<Vec<Place>> =
                places.get_or_init(|| grammar::places(property, &value));
            places.as_deref()
        };
        let place = || places()?.iter().find(|place| place.start == function.start);
        let kind = calc.kind.bits()?;
        // a length is no number, though a page's own sheet may leave out its unit
        if kind == grammar::NUMBER && places().is_some() && place().is_none() {
            return None;
        }
        let found = calc.plain().or_else(|| {
            let known = |containing, font_size| {
                let value = calc.find(containing, font_size)?;
                Some((value, calc.kind.unit()?))
            };
            let found = known(None, None);
            // what percentages are of is known to layout alone where they can be lengths
            let length = kind & grammar::LENGTH != 0
                || kind == grammar::PERCENT && place().is_none_or(Place::takes_lengths);
            match length {
                true => found,
                false => found.or_else(|| known(Some(100.0), Some(font_size().into()))),
            }
        });
        // an em from math sizes a font otherwise than one written out, and on the way to an endless
        // length each step is endless too
        let found = found.filter(|(value, unit)| {
            kind & grammar::LENGTH == 0
                || value.is_finite() && (unit.is_fixed() || !property.starts_with("font"))
        });
        let Some((value_of, unit)) = found else {
            // a slash between two values is looked for without regard to one in a function
            let text = value[function].contains('/').then(|| calc.text(&number));
            return text;
        };
        let in_range = kind != grammar::NUMBER && value_of >= 0.0 && value_of.is_finite();
        let value_of = match in_range {
            true => value_of,
            false => fitted(value_of, unit, place()),
        };
        Some(unit.text(value_of, &number))
    };
    match rewritten(&value, &settle) {
        Some(text) => Cow::Owned(text),
        None => value,
    }
}

// a result of math in the range of its place, where a value written out would be refused outside
fn fitted(value: f64, unit: Unit, place: Option<&Place>) -> f64 {
    let most = match unit.measure {
        Measure::Number | Measure::Percent | Measure::Deg => f64::from(f32::MAX),
        Measure::Time => f64::MAX,
        _ => f64::from(MOST_LENGTH),
    };
    let value = if value.is_nan() { 0.0 } else { value };
    place
        .map_or(value, |place| place.fit(value))
        .clamp(-most, most)
}

// a value with the lengths of its math in pixels, as it computes for an element of this font size
pub(crate) fn computed(
    property: &str,
    value: &str,
    font_size: f32,
    number: &dyn Fn(f64) -> String,
) -> Option<String> {
    let places = OnceCell::new();
    let compute = |function: Range<usize>, calc: Calc| {
        let calc = calc.computed(font_size.into())?.shortened();
        let Some((value_of, unit)) = calc.plain() else {
            return Some(calc.text(number));
        };
        let places: &Option<Vec<Place>> = places.get_or_init(|| grammar::places(property, value));
        let mut places = places.iter().flatten();
        let place = places.find(|place| place.start == function.start);
        Some(unit.text(fitted(value_of, unit, place), number))
    };
    rewritten(value, &compute)
}

// a value of a registered property as it computes, none where it is not of these kinds. the first
// value, which has no font size to go by, may hang on the viewport alone and is kept if it does
pub(super) fn registered(value: &str, taken: u8, font_size: Option<f32>) -> Option<String> {
    let calc = Parser::new(value, Names::Nothing).whole()?;
    let kind = calc.kind.bits()?;
    let zero = value.parse() == Ok(0.0) && taken & grammar::LENGTH != 0;
    if value.starts_with('(') || !zero && kind & !taken != 0 {
        return None;
    }
    let number = match kind {
        grammar::NUMBER => calc.find(Some(100.0), font_size.map(f64::from)),
        _ => None,
    };
    let calc = match (number, font_size) {
        _ if zero => Calc::value(0.0, Unit::PX),
        (Some(number), _) => Calc::value(number, Unit::NUMBER),
        (None, Some(font_size)) => calc.computed(font_size.into())?.shortened(),
        (None, None) if calc.holds(&|_, unit| unit.hangs_on_element()) => return None,
        (None, None) => calc,
    };
    let number = |value: f64| format_clean_number((value as f32).clamp(f32::MIN, f32::MAX));
    Some(match calc.plain() {
        Some((value, unit)) => unit.text(fitted(value, unit, None), &number),
        None => calc.text(&number),
    })
}

// a number with a unit as it computes, in the one of its kind that hangs on nothing
pub(crate) fn computed_unit(value: f64, unit: &str, font_size: f32) -> Option<(f64, &'static str)> {
    let (unit, each) = Unit::named(unit)?;
    let value = unit.measured(value * each, None, Some(font_size.into()))?;
    let unit = unit.kind().unit()?;
    Some((unit.shown(fitted(value, unit, None)), unit.name))
}

// a length as it computes, its percentages kept, none for auto
pub(crate) fn length_text(
    length: Length,
    font_size: f32,
    number: &dyn Fn(f64) -> String,
) -> Option<String> {
    let of_terms = |terms: &LengthTerms| {
        let rest = LengthTerms {
            percent: 0.0,
            ..*terms
        };
        let rest = f64::from(rest.resolve(0.0, font_size));
        let percent = f64::from(terms.percent);
        let (rest_of, percent_of) = (
            Calc::value(rest, Unit::PX),
            Calc::value(percent, Unit::PERCENT),
        );
        match (percent == 0.0, rest == 0.0) {
            (true, _) => Some(rest_of),
            (_, true) => Some(percent_of),
            _ => percent_of.plus(rest_of, false),
        }
    };
    let called = |function: Function, list: super::TermsList| {
        let arguments = list.terms().iter().map(of_terms).collect::<Option<_>>()?;
        Calc::call(function, arguments)
    };
    let calc = match length {
        Length::Auto => return None,
        Length::Calc(list) => of_terms(list.terms().first()?)?,
        Length::Clamp(list) => called(Function::Clamp, list)?,
        Length::Smallest(list) => called(Function::Min, list)?,
        Length::Largest(list) => called(Function::Max, list)?,
        Length::Math(id) => id.stored()?.computed(font_size.into())?.shortened(),
        Length::Percent(percent) => Calc::value(percent.into(), Unit::PERCENT),
        _ => Calc::value(length.resolve(0.0, font_size)?.into(), Unit::PX),
    };
    Some(match calc.plain() {
        Some((value, unit)) => unit.text(value, number),
        None => calc.text(number),
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    // the answers are chromium's
    #[test]
    fn a_function_is_written_as_far_as_it_can_be_worked_out() {
        for (source, text) in [
            // values of one unit together, percentages first and lengths by the names of their units
            ("calc(1px + 2px + 10%)", "calc(10% + 3px)"),
            (
                "calc(2vw - 1rem + 1in - 3em + 4%)",
                "calc(4% - 3em + 96px - 1rem + 2vw)",
            ),
            ("calc(1turn / 4)", "calc(90deg)"),
            ("calc(300ms * 2)", "calc(0.6s)"),
            ("CALC(1PX * (2 + 3))", "calc(5px)"),
            ("-webkit-calc(1px * 2)", "calc(2px)"),
            ("calc(1em - 1em + 1px)", "calc(0em + 1px)"),
            ("calc(1px - (2em - 3px))", "calc(-2em + 4px)"),
            // a number reaches into a sum of two values and no more
            ("calc((10% + 3px) / 2)", "calc(5% + 1.5px)"),
            (
                "calc((10% + 3px + 1em) / 2)",
                "calc(0.5 * (10% + 1em + 3px))",
            ),
            (
                "calc(min(10%, 3px) * 2 * 3 - 2px)",
                "calc(-2px + (6 * min(10%, 3px)))",
            ),
            (
                "calc((2 + sign(1em)) * 1px * 3)",
                "calc(3px * (2 + sign(1em)))",
            ),
            ("calc(1em * 2 / sign(1em))", "calc(2em / sign(1em))"),
            ("calc(1em / (1 / sign(1em)))", "calc(1em * sign(1em))"),
            (
                "calc(1 / sign(1em) * sign(1rem))",
                "calc((1 / sign(1em)) * sign(1rem))",
            ),
            ("calc(min(1em, 2px) / 0)", "calc(min(1em, 2px) / 0)"),
            ("min(10%)", "calc(10%)"),
            ("max(1px, 3px, 2em)", "max(1px, 3px, 2em)"),
            ("clamp(none, 2em, 3px)", "min(2em, 3px)"),
            ("clamp(1px, 2em, none)", "max(1px, 2em)"),
            ("round(nearest, 1em, 3px)", "round(1em, 3px)"),
            ("round(up, 1em + 1px, 1px * 2)", "round(up, 1em + 1px, 2px)"),
            ("round(sign(1em), 1)", "round(sign(1em))"),
            ("atan2(1em, 1px)", "calc(atan2(1em, 1px))"),
            ("abs(-1em)", "abs(-1em)"),
            ("progress(1em, 0em, 4em)", "calc(0.25)"),
            // a quantity multiplied or divided by another stays in the order it came in
            (
                "calc(1px * (100vw - 320px) / (1200px - 320px))",
                "calc((1px * (-320px + 100vw)) / 880px)",
            ),
            (
                "calc((1em * 1px / 1px) - 1px + 2px)",
                "calc((((1em * 1px) / 1px) - 1px) + 2px)",
            ),
            (
                "calc(1em * 1s / 1ms / 4)",
                "calc(((1em * 1s) / 0.001s) * 0.25)",
            ),
            (
                "calc(100% * exp(100% / 400px - 1))",
                "calc(100% * exp((100% / 400px) - 1))",
            ),
            ("calc(1px / 0)", "calc(infinity * 1px)"),
            ("calc(1em - infinity * 1px)", "calc(1em - infinity * 1px)"),
            ("calc(0deg / 0)", "calc(NaN * 1deg)"),
            ("calc(-1 / 0)", "calc(-infinity)"),
        ] {
            let number = |value: f64| value.to_string();
            let written = written(source, false, &number);
            assert_eq!(written.as_deref(), Some(text), "{source}");
            assert_eq!(
                self::written(text, false, &number).as_deref(),
                Some(text),
                "{source}"
            );
        }
        let channel = written("calc((r + 10) / 2)", true, &|value| value.to_string());
        assert_eq!(channel.as_deref(), Some("calc(0.5 * (10 + r))"));
    }

    #[test]
    fn a_registered_value_computes_to_plain_units() {
        use grammar::{ANGLE, LENGTH, NUMBER, PERCENT, TIME};
        // the same is the first value where it hangs on nothing
        for (value, kinds, computed, first) in [
            ("0", LENGTH, "0px", "0px"),
            (
                "calc(1in + 10%)",
                LENGTH | PERCENT,
                "calc(10% + 96px)",
                "calc(10% + 96px)",
            ),
            (
                "calc(10% + 0px)",
                LENGTH | PERCENT,
                "10%",
                "calc(10% + 0px)",
            ),
            ("calc(1em + 2px)", LENGTH, "22px", ""),
            ("calc(10vw + 1px)", LENGTH, "81px", "calc(1px + 10vw)"),
            ("calc(1em / 1px)", NUMBER, "20", ""),
            ("calc(100% / 400px)", NUMBER, "0.25", "0.25"),
            ("calc(1000ms + 1s)", TIME, "2s", "2s"),
            ("calc(1turn / 4)", ANGLE, "90deg", "90deg"),
            ("(2px)", LENGTH, "", ""),
            ("0", ANGLE, "", ""),
            ("calc(0% + 2px)", LENGTH, "", ""),
            ("calc(1deg * sign(10%))", ANGLE, "", ""),
        ] {
            let text = |font_size| registered(value, kinds, font_size).unwrap_or_default();
            assert_eq!(
                (text(Some(20.0)), text(None)),
                (computed.into(), first.into()),
                "{value}"
            );
        }
    }

    #[test]
    fn math_settles_in_the_range_of_its_place() {
        for (property, value, settled) in [
            ("flex-shrink", "calc(-1)", "0"),
            ("order", "calc(2.5)", "3"),
            ("order", "calc(-1.5)", "-1"),
            ("opacity", "max(10%, 20%)", "20%"),
            ("column-count", "calc(1 / 3)", "1"),
            ("grid-row", "calc(-1) / span calc(1 - 4)", "-1 / span 1"),
            (
                "animation",
                "x calc(-1s) calc(-1s) calc(1 + 2)",
                "x 0s -1s 3",
            ),
            (
                "font",
                "calc(700 * 2) calc(10px * 2) / calc(1 + 1) serif",
                "1000 20px / 2 serif",
            ),
            (
                "filter",
                "opacity(calc(2)) blur(calc(-1px))",
                "opacity(1) blur(0px)",
            ),
            (
                "border-radius",
                "calc(10px / 2) calc((100% - 2em) / 2)",
                "5px calc(50% - 1em)",
            ),
            // a number hangs on the font size, which is ten pixels here, and a length is left to layout
            ("scale", "calc(sign(1em - 20px) + 3)", "2"),
            ("width", "calc(100% - 1em)", "calc(100% - 1em)"),
            ("border-width", "calc(-1em) calc(1em * 2)", "0em 2em"),
            ("font-size", "calc(1em * 2)", "calc(1em * 2)"),
            // a number is no length
            ("width", "calc(2 * 3)", "calc(2 * 3)"),
            // a percentage is one of a length only where there are lengths
            ("scale", "calc(100% / 400px)", "0.25"),
            (
                "width",
                "calc(1px * round(100% / 25px))",
                "calc(1px * round(100% / 25px))",
            ),
            ("order", "calc(4 * tan(atan2(1% + 1px, 1% + 1px)))", "4"),
            ("content", "\"calc(1px + 1px)\"", "\"calc(1px + 1px)\""),
        ] {
            assert_eq!(
                super::settled(property, Cow::Borrowed(value), &|| 10.0),
                settled,
                "{property}: {value}"
            );
        }
    }
}
