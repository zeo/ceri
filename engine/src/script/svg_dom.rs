// the live values svg elements hand script: lengths, transforms, points, lists of them and the
// animated wrappers around them, each a view over the text of one attribute

use super::interfaces::Access;
use super::object::{JsObject, ObjectClass, ObjectHandle, Property, Slot, array_index, new_object};
use super::realm::{Builder, Native};
use super::*;
use crate::svg::{self, Affine};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum SvgKind {
    Length,
    Number,
    Transform,
    Matrix,
    AspectRatio,
    Rect,
    Point,
    Whole,
    Boolean,
    Angle,
    // the first or the second number of an attribute that gives both at once, or one for both
    NumberPart(bool),
    WholePart(bool),
    // whether a marker turns with its path or stands at an angle
    Orient,
    // its keywords, numbered from one
    Enumeration(&'static [&'static str]),
    Text,
    Lengths,
    Numbers,
    Transforms,
    Points,
    Texts,
}

use SvgKind::{
    Angle, AspectRatio, Boolean, Enumeration, Length, Lengths, Matrix, Number, NumberPart, Numbers,
    Orient, Point, Points, Rect, Text, Texts, Transform, Transforms, Whole, WholePart,
};

impl SvgKind {
    fn item(self) -> Option<SvgKind> {
        Some(match self {
            Lengths => Length,
            Numbers => Number,
            Transforms => Transform,
            Points => Point,
            Texts => Text,
            _ => return None,
        })
    }
}

#[derive(Clone)]
pub(super) enum Place {
    Detached(String),
    // an element's attribute, or one item of the list it holds
    Attribute(ElementHandle, Option<usize>),
}

#[derive(Clone)]
pub(super) struct SvgValue {
    kind: SvgKind,
    attr: &'static str,
    default: &'static str,
    animated: bool,
    read_only: bool,
    place: RefCell<Place>,
}

impl SvgValue {
    pub(super) fn owner(&self) -> Option<ElementHandle> {
        match &*self.place.borrow() {
            Place::Attribute(owner, _) => Some(owner.clone()),
            Place::Detached(_) => None,
        }
    }

    fn interface(&self) -> &'static str {
        match (self.kind, self.animated) {
            (Length, true) => "SVGAnimatedLength",
            (Length, false) => "SVGLength",
            (Number | NumberPart(_), true) => "SVGAnimatedNumber",
            (Number | NumberPart(_), false) => "SVGNumber",
            (Whole | WholePart(_), _) => "SVGAnimatedInteger",
            (Boolean, _) => "SVGAnimatedBoolean",
            (Angle, true) => "SVGAnimatedAngle",
            (Angle, false) => "SVGAngle",
            (Transform, _) => "SVGTransform",
            (Matrix, _) => "SVGMatrix",
            (AspectRatio, true) => "SVGAnimatedPreserveAspectRatio",
            (AspectRatio, false) => "SVGPreserveAspectRatio",
            (Rect, true) => "SVGAnimatedRect",
            (Rect, false) => "SVGRect",
            (Point, _) => "SVGPoint",
            (Enumeration(_) | Orient, _) => "SVGAnimatedEnumeration",
            (Text, _) => "SVGAnimatedString",
            (Lengths, true) => "SVGAnimatedLengthList",
            (Lengths, false) => "SVGLengthList",
            (Numbers, true) => "SVGAnimatedNumberList",
            (Numbers, false) => "SVGNumberList",
            (Transforms, true) => "SVGAnimatedTransformList",
            (Transforms, false) => "SVGTransformList",
            (Points, _) => "SVGPointList",
            (Texts, _) => "SVGStringList",
        }
    }
}

#[derive(Clone, Copy, Debug)]
pub(super) struct SvgMember {
    interface: &'static str,
    name: &'static str,
    access: Access,
}

pub(super) const INTERFACES: &[&str] = &[
    "SVGAngle",
    "SVGAnimatedAngle",
    "SVGAnimatedBoolean",
    "SVGAnimatedEnumeration",
    "SVGAnimatedInteger",
    "SVGAnimatedLength",
    "SVGAnimatedLengthList",
    "SVGAnimatedNumber",
    "SVGAnimatedNumberList",
    "SVGAnimatedPreserveAspectRatio",
    "SVGAnimatedRect",
    "SVGAnimatedTransformList",
    "SVGLength",
    "SVGLengthList",
    "SVGMatrix",
    "SVGNumber",
    "SVGNumberList",
    "SVGPoint",
    "SVGPointList",
    "SVGPreserveAspectRatio",
    "SVGRect",
    "SVGStringList",
    "SVGTransform",
    "SVGTransformList",
    "SVGUnitTypes",
];

type Entry = (&'static str, Shape);

#[derive(Clone, Copy)]
enum Shape {
    Get,
    GetSet,
    Call(u32),
}

use Shape::{Call, Get, GetSet};

const LIST: &[Entry] = &[
    ("length", Get),
    ("numberOfItems", Get),
    ("appendItem", Call(1)),
    ("clear", Call(0)),
    ("getItem", Call(1)),
    ("initialize", Call(1)),
    ("insertItemBefore", Call(2)),
    ("removeItem", Call(1)),
    ("replaceItem", Call(2)),
];

const MEMBERS: &[(&str, &[Entry])] = &[
    ("SVGNumber", &[("value", GetSet)]),
    (
        "SVGAngle",
        &[
            ("unitType", Get),
            ("value", GetSet),
            ("valueInSpecifiedUnits", GetSet),
            ("valueAsString", GetSet),
            ("convertToSpecifiedUnits", Call(1)),
            ("newValueSpecifiedUnits", Call(2)),
        ],
    ),
    (
        "SVGLength",
        &[
            ("unitType", Get),
            ("value", GetSet),
            ("valueInSpecifiedUnits", GetSet),
            ("valueAsString", GetSet),
            ("convertToSpecifiedUnits", Call(1)),
            ("newValueSpecifiedUnits", Call(2)),
        ],
    ),
    (
        "SVGTransform",
        &[
            ("type", Get),
            ("matrix", Get),
            ("angle", Get),
            ("setMatrix", Call(1)),
            ("setRotate", Call(3)),
            ("setScale", Call(2)),
            ("setSkewX", Call(1)),
            ("setSkewY", Call(1)),
            ("setTranslate", Call(2)),
        ],
    ),
    (
        "SVGTransformList",
        &[
            ("consolidate", Call(0)),
            ("createSVGTransformFromMatrix", Call(1)),
        ],
    ),
    (
        "SVGPreserveAspectRatio",
        &[("align", GetSet), ("meetOrSlice", GetSet)],
    ),
    (
        "SVGRect",
        &[
            ("x", GetSet),
            ("y", GetSet),
            ("width", GetSet),
            ("height", GetSet),
        ],
    ),
    (
        "SVGPoint",
        &[("x", GetSet), ("y", GetSet), ("matrixTransform", Call(1))],
    ),
    (
        "SVGMatrix",
        &[
            ("a", GetSet),
            ("b", GetSet),
            ("c", GetSet),
            ("d", GetSet),
            ("e", GetSet),
            ("f", GetSet),
            ("flipX", Call(0)),
            ("flipY", Call(0)),
            ("inverse", Call(0)),
            ("multiply", Call(1)),
            ("rotate", Call(1)),
            ("rotateFromVector", Call(2)),
            ("scale", Call(1)),
            ("scaleNonUniform", Call(2)),
            ("skewX", Call(1)),
            ("skewY", Call(1)),
            ("translate", Call(2)),
        ],
    ),
];

// each interface's constants, numbered from zero
const CONSTANTS: &[(&str, &[&str])] = &[
    (
        "SVGAngle",
        &[
            "SVG_ANGLETYPE_UNKNOWN",
            "SVG_ANGLETYPE_UNSPECIFIED",
            "SVG_ANGLETYPE_DEG",
            "SVG_ANGLETYPE_RAD",
            "SVG_ANGLETYPE_GRAD",
        ],
    ),
    (
        "SVGLength",
        &[
            "SVG_LENGTHTYPE_UNKNOWN",
            "SVG_LENGTHTYPE_NUMBER",
            "SVG_LENGTHTYPE_PERCENTAGE",
            "SVG_LENGTHTYPE_EMS",
            "SVG_LENGTHTYPE_EXS",
            "SVG_LENGTHTYPE_PX",
            "SVG_LENGTHTYPE_CM",
            "SVG_LENGTHTYPE_MM",
            "SVG_LENGTHTYPE_IN",
            "SVG_LENGTHTYPE_PT",
            "SVG_LENGTHTYPE_PC",
        ],
    ),
    (
        "SVGTransform",
        &[
            "SVG_TRANSFORM_UNKNOWN",
            "SVG_TRANSFORM_MATRIX",
            "SVG_TRANSFORM_TRANSLATE",
            "SVG_TRANSFORM_SCALE",
            "SVG_TRANSFORM_ROTATE",
            "SVG_TRANSFORM_SKEWX",
            "SVG_TRANSFORM_SKEWY",
        ],
    ),
    (
        "SVGPreserveAspectRatio",
        &[
            "SVG_PRESERVEASPECTRATIO_UNKNOWN",
            "SVG_PRESERVEASPECTRATIO_NONE",
            "SVG_PRESERVEASPECTRATIO_XMINYMIN",
            "SVG_PRESERVEASPECTRATIO_XMIDYMIN",
            "SVG_PRESERVEASPECTRATIO_XMAXYMIN",
            "SVG_PRESERVEASPECTRATIO_XMINYMID",
            "SVG_PRESERVEASPECTRATIO_XMIDYMID",
            "SVG_PRESERVEASPECTRATIO_XMAXYMID",
            "SVG_PRESERVEASPECTRATIO_XMINYMAX",
            "SVG_PRESERVEASPECTRATIO_XMIDYMAX",
            "SVG_PRESERVEASPECTRATIO_XMAXYMAX",
        ],
    ),
    (
        "SVGPreserveAspectRatio",
        &[
            "SVG_MEETORSLICE_UNKNOWN",
            "SVG_MEETORSLICE_MEET",
            "SVG_MEETORSLICE_SLICE",
        ],
    ),
    (
        "SVGUnitTypes",
        &[
            "SVG_UNIT_TYPE_UNKNOWN",
            "SVG_UNIT_TYPE_USERSPACEONUSE",
            "SVG_UNIT_TYPE_OBJECTBOUNDINGBOX",
        ],
    ),
];

const TRANSFORMS: [&str; 6] = ["matrix", "translate", "scale", "rotate", "skewX", "skewY"];
// the units of an angle and how many degrees each is
const ANGLES: [(&str, f64); 4] = [
    ("", 1.0),
    ("deg", 1.0),
    ("rad", 180.0 / std::f64::consts::PI),
    ("grad", 0.9),
];
const UNITS: [&str; 10] = ["", "%", "em", "ex", "px", "cm", "mm", "in", "pt", "pc"];
const ALIGNS: [&str; 10] = [
    "none", "xMinYMin", "xMidYMin", "xMaxYMin", "xMinYMid", "xMidYMid", "xMaxYMid", "xMinYMax",
    "xMidYMax", "xMaxYMax",
];
const RECT_FIELDS: [&str; 4] = ["x", "y", "width", "height"];
const MATRIX_FIELDS: [&str; 6] = ["a", "b", "c", "d", "e", "f"];

pub(super) fn define_members(build: &Builder, hosts: &HashMap<&'static str, ObjectHandle>) {
    let constant = |value: usize| Property {
        slot: Slot::Data(Value::Number(value as f64)),
        enumerable: true,
        writable: false,
        configurable: false,
    };
    for (interface, names) in CONSTANTS {
        let prototype = &hosts[interface];
        let constructor = prototype.borrow().get("constructor").cloned();
        for (value, name) in names.iter().enumerate() {
            if let Some(Value::Object(constructor)) = &constructor {
                constructor
                    .borrow_mut()
                    .define((*name).to_string(), constant(value));
            }
            prototype
                .borrow_mut()
                .define((*name).to_string(), constant(value));
        }
    }
    for interface in INTERFACES {
        let list = interface.ends_with("List") && !interface.contains("Animated");
        if interface.starts_with("SVGAnimated") {
            let base = match *interface {
                "SVGAnimatedNumber"
                | "SVGAnimatedEnumeration"
                | "SVGAnimatedInteger"
                | "SVGAnimatedBoolean" => GetSet,
                _ => Get,
            };
            define(
                build,
                hosts,
                interface,
                &[("baseVal", base), ("animVal", Get)],
            );
        }
        if list {
            define(build, hosts, interface, LIST);
            build.method(
                &hosts[interface],
                symbol_key!(iterator),
                Native::ArrayValues,
                0,
            );
        }
    }
    define(
        build,
        hosts,
        "SVGAnimatedString",
        &[("baseVal", GetSet), ("animVal", Get)],
    );
    for (interface, members) in MEMBERS {
        define(build, hosts, interface, members);
    }
}

fn define(
    build: &Builder,
    hosts: &HashMap<&'static str, ObjectHandle>,
    interface: &'static str,
    members: &[Entry],
) {
    let target = &hosts[interface];
    for &(name, shape) in members {
        let native = |access| {
            Native::Svg(SvgMember {
                interface,
                name,
                access,
            })
        };
        let property = if let Call(length) = shape {
            let function = build.function(native(Access::Call), name, length);
            Property {
                enumerable: true,
                ..Property::data(Value::Object(function))
            }
        } else {
            let get = build.function(native(Access::Get), &format!("get {name}"), 0);
            let set = matches!(shape, GetSet).then(|| {
                Value::Object(build.function(native(Access::Set), &format!("set {name}"), 1))
            });
            Property {
                slot: Slot::accessor(Some(Value::Object(get)), set),
                enumerable: true,
                writable: false,
                configurable: true,
            }
        };
        target.borrow_mut().define(name.to_string(), property);
    }
}

// a number as an attribute shows it, to six significant digits
fn short(value: f64) -> String {
    format!("{value:.5e}")
        .parse::<f64>()
        .map_or_else(|_| value.to_string(), |rounded| rounded.to_string())
}

// the numbers of a value's text as an attribute shows them
fn shortened(text: &str) -> String {
    text.split_inclusive([' ', '(', ')'])
        .map(|token| {
            let body = token.trim_end_matches([' ', '(', ')']);
            match body.parse::<f64>() {
                Ok(number) => short(number) + &token[body.len()..],
                Err(_) => token.to_string(),
            }
        })
        .collect()
}

fn joined(numbers: &[f64]) -> String {
    let words: Vec<String> = numbers.iter().map(f64::to_string).collect();
    words.join(" ")
}

fn floats(text: &str) -> Option<Vec<f64>> {
    Some(
        svg::parse_numbers(text)?
            .into_iter()
            .map(f64::from)
            .collect(),
    )
}

// a length's number and its unit in lower case
fn length_parts(text: &str) -> Option<(f64, String)> {
    let text = text.trim();
    let body = text.trim_end_matches(|c: char| c.is_ascii_alphabetic() || c == '%');
    let unit = text[body.len()..].to_ascii_lowercase();
    if !UNITS.contains(&unit.as_str()) {
        crate::css::parse_length(text)?;
    }
    let number = body
        .parse::<f64>()
        .ok()
        .filter(|number| number.is_finite())?;
    Some((number, unit))
}

fn angle_parts(text: &str) -> Option<(f64, usize)> {
    let text = text.trim();
    let body = text.trim_end_matches(|c: char| c.is_ascii_alphabetic());
    let unit = text[body.len()..].to_ascii_lowercase();
    let unit = ANGLES.iter().position(|(known, _)| *known == unit)?;
    let number = body.parse::<f64>().ok()?;
    number.is_finite().then_some((number, unit))
}

fn unit_type(unit: &str) -> usize {
    UNITS
        .iter()
        .position(|known| *known == unit)
        .map_or(0, |index| index + 1)
}

fn valid(kind: SvgKind, text: &str) -> bool {
    match kind {
        Length => length_parts(text).is_some(),
        Number => text.trim().trim_end_matches('%').parse::<f64>().is_ok(),
        Whole => text.trim().parse::<i32>().is_ok(),
        Boolean => matches!(text, "true" | "false"),
        Angle => angle_parts(text).is_some(),
        NumberPart(_) | WholePart(_) => {
            floats(text).is_some_and(|numbers| matches!(numbers.len(), 1 | 2))
        }
        Rect => floats(text).is_some_and(|numbers| numbers.len() == 4),
        AspectRatio => ALIGNS.contains(&text.split_whitespace().next().unwrap_or_default()),
        Enumeration(keywords) => keywords.contains(&text),
        _ => true,
    }
}

// a list attribute as the texts of its items
fn pieces(kind: SvgKind, text: &str) -> Vec<String> {
    let words = || {
        text.split(|c: char| c.is_ascii_whitespace() || c == ',')
            .filter(|word| !word.is_empty())
            .map(str::to_string)
            .collect::<Vec<_>>()
    };
    match kind {
        Lengths => {
            let words = words();
            if words.iter().all(|word| valid(Length, word)) {
                words
            } else {
                Vec::new()
            }
        }
        Texts => words(),
        Numbers => floats(text)
            .unwrap_or_default()
            .iter()
            .map(f64::to_string)
            .collect(),
        Points => floats(text)
            .unwrap_or_default()
            .as_chunks::<2>()
            .0
            .iter()
            .map(|pair| joined(pair))
            .collect(),
        Transforms if svg::parse_transform(text).is_some() => text
            .split_inclusive(')')
            .filter_map(|piece| {
                let (name, arguments) = piece.trim_end_matches(')').split_once('(')?;
                let name = name.trim_matches(|c: char| c.is_ascii_whitespace() || c == ',');
                let mut numbers = floats(arguments)?;
                match (name, numbers.as_slice()) {
                    ("translate", [_]) => numbers.push(0.0),
                    ("scale", &[both]) => numbers.push(both),
                    _ => {}
                }
                Some(format!("{name}({})", joined(&numbers)))
            })
            .collect(),
        _ => Vec::new(),
    }
}

fn transform_parts(text: &str) -> (&str, Vec<f64>) {
    let (name, arguments) = text
        .trim_end_matches(')')
        .split_once('(')
        .unwrap_or(("matrix", "1 0 0 1 0 0"));
    let numbers = arguments
        .split(' ')
        .filter_map(|word| word.parse().ok())
        .collect();
    (name, numbers)
}

fn transform_matrix(text: &str) -> [f64; 6] {
    let (name, numbers) = transform_parts(text);
    match (name, <[f64; 6]>::try_from(numbers)) {
        ("matrix", Ok(matrix)) => matrix,
        _ => svg::parse_transform(text)
            .unwrap_or(svg::IDENTITY)
            .map(f64::from),
    }
}

fn matrix_text(matrix: [f64; 6]) -> String {
    format!("matrix({})", joined(&matrix))
}

fn times(outer: [f64; 6], inner: [f64; 6]) -> [f64; 6] {
    let [a, b, c, d, e, f] = outer;
    let [g, h, i, j, k, l] = inner;
    [
        a * g + c * h,
        b * g + d * h,
        a * i + c * j,
        b * i + d * j,
        a * k + c * l + e,
        b * k + d * l + f,
    ]
}

fn detached(kind: SvgKind, text: String) -> SvgValue {
    SvgValue {
        kind,
        attr: "",
        default: "",
        animated: false,
        read_only: false,
        place: RefCell::new(Place::Detached(text)),
    }
}

fn is_svg_root(document: &Document, node: NodeId) -> bool {
    document.element(node).is_some_and(|element| {
        element.namespace == crate::dom::Namespace::Svg && element.name == "svg"
    })
}

impl ScriptRuntime {
    fn svg_object(&self, value: SvgValue) -> Value {
        let prototype = self.intrinsics.hosts[value.interface()].clone();
        Value::Object(new_object(JsObject::with_prototype(
            Some(prototype),
            ObjectClass::Svg(Rc::new(value)),
        )))
    }

    fn svg_detached(&self, kind: SvgKind, text: String) -> Value {
        self.svg_object(detached(kind, text))
    }

    fn svg_matrix_value(&self, matrix: [f64; 6]) -> Value {
        self.svg_detached(Matrix, matrix_text(matrix))
    }

    pub(super) fn svg_rect_value(&self, [x, y, width, height]: [f32; 4]) -> Value {
        self.svg_detached(Rect, joined(&[x, y, width, height].map(f64::from)))
    }

    fn svg_point_value(&self, (x, y): (f32, f32)) -> Value {
        self.svg_detached(Point, joined(&[x, y].map(f64::from)))
    }

    // what an element's interface answers for an attribute: r.x, or poly.points
    pub(super) fn svg_attribute(
        &self,
        owner: &ElementHandle,
        attr: &'static str,
        kind: SvgKind,
        default: &'static str,
        animated: bool,
    ) -> Value {
        self.svg_object(SvgValue {
            kind,
            attr,
            default,
            animated,
            read_only: false,
            place: RefCell::new(Place::Attribute(owner.clone(), None)),
        })
    }

    // the attribute a value is held in, an xlink:href standing in for a missing href
    fn svg_attribute_name(&self, value: &SvgValue, owner: &ElementHandle) -> &'static str {
        if value.attr == "href"
            && self.element_attribute(owner, "href").is_none()
            && self.element_attribute(owner, "xlink:href").is_some()
        {
            "xlink:href"
        } else {
            value.attr
        }
    }

    fn svg_text(&self, value: &SvgValue) -> String {
        let place = value.place.borrow();
        let (owner, index) = match &*place {
            Place::Detached(text) => return text.clone(),
            Place::Attribute(owner, index) => (owner, *index),
        };
        let held = self.element_attribute(owner, self.svg_attribute_name(value, owner));
        if let Some(index) = index {
            let list = match value.kind {
                Length => Lengths,
                Number => Numbers,
                Point => Points,
                _ => Transforms,
            };
            return pieces(list, &held.unwrap_or_default())
                .into_iter()
                .nth(index)
                .unwrap_or_else(|| empty_item(value.kind).to_string());
        }
        match held {
            Some(text) if valid(value.kind, &text) => text,
            None if value.attr == "textLength" => {
                let run = self.svg_scene(owner.id).map_or(0.0, |(_, scene)| {
                    svg::Character::length(scene.characters(owner.id))
                });
                run.to_string()
            }
            _ => value.default.to_string(),
        }
    }

    fn svg_write(&mut self, value: &SvgValue, text: String) {
        let place = value.place.borrow().clone();
        match place {
            Place::Detached(_) => *value.place.borrow_mut() = Place::Detached(text),
            Place::Attribute(owner, None) => {
                let name = self.svg_attribute_name(value, &owner);
                let text = if value.kind == Text {
                    text
                } else {
                    shortened(&text)
                };
                self.set_element_attribute(&owner, name, text);
            }
            Place::Attribute(owner, Some(index)) => {
                let kind = match value.kind {
                    Length => Lengths,
                    Number => Numbers,
                    Point => Points,
                    _ => Transforms,
                };
                let held = self
                    .element_attribute(&owner, value.attr)
                    .unwrap_or_default();
                let mut items = pieces(kind, &held);
                if let Some(item) = items.get_mut(index) {
                    *item = text;
                    self.set_element_attribute(&owner, value.attr, shortened(&items.join(" ")));
                }
            }
        }
    }

    fn svg_items(&self, value: &SvgValue) -> Vec<String> {
        pieces(value.kind, &self.svg_text(value))
    }

    fn svg_item(&self, list: &SvgValue, index: usize, text: String) -> Value {
        match (list.kind.item(), list.owner()) {
            (Some(kind), Some(owner)) if kind != Text => self.svg_object(SvgValue {
                kind,
                animated: false,
                place: RefCell::new(Place::Attribute(owner, Some(index))),
                ..list.clone()
            }),
            _ => Value::String(text.into()),
        }
    }

    // list[index], which is undefined past the end where getItem throws
    pub(super) fn svg_index(&self, list: &SvgValue, key: &str) -> Option<Value> {
        list.kind.item()?;
        let index = array_index(key)? as usize;
        let text = self.svg_items(list).into_iter().nth(index)?;
        Some(self.svg_item(list, index, text))
    }

    fn svg_error<T>(&mut self, name: &str, message: &str) -> Result<T, ScriptError> {
        Err(self.throw_value(dom_exception(name, message)))
    }

    // the first arguments as finite numbers
    fn svg_numbers<const N: usize>(
        &mut self,
        arguments: &[Value],
    ) -> Result<[f64; N], ScriptError> {
        if arguments.len() < N {
            return Err(self.type_error(format!(
                "{N} arguments required, but only {} present.",
                arguments.len()
            )));
        }
        let mut numbers = [0.0; N];
        for (number, argument) in numbers.iter_mut().zip(arguments) {
            *number = self.coerce_number(argument.clone())?;
            if !number.is_finite() {
                return Err(self.type_error("The provided value is non-finite."));
            }
        }
        Ok(numbers)
    }

    // the named fields of a dictionary such as DOMPointInit, or of any object that has them
    fn svg_fields<const N: usize>(
        &mut self,
        init: &Value,
        names: [&str; N],
        mut fields: [f64; N],
    ) -> Result<[f64; N], ScriptError> {
        if matches!(init, Value::Undefined | Value::Null) {
            return Ok(fields);
        }
        if super::operations::is_primitive(init) {
            return Err(self.type_error("The provided value is not an object."));
        }
        for (field, name) in fields.iter_mut().zip(names) {
            match self.get_property(init, name)? {
                Value::Undefined => {}
                value => *field = self.coerce_number(value)?,
            }
        }
        Ok(fields)
    }

    fn svg_point(&mut self, init: &Value) -> Result<(f32, f32), ScriptError> {
        let [x, y] = self.svg_fields(init, ["x", "y"], [0.0; 2])?;
        Ok((x as f32, y as f32))
    }

    fn svg_matrix(&mut self, init: &Value) -> Result<[f64; 6], ScriptError> {
        self.svg_fields(init, MATRIX_FIELDS, [1.0, 0.0, 0.0, 1.0, 0.0, 0.0])
    }

    pub(super) fn call_svg(
        &mut self,
        member: SvgMember,
        this: &Value,
        arguments: &[Value],
    ) -> Result<Value, ScriptError> {
        let value = match this {
            // an element's className, which has a value form of its own
            Value::AnimatedClass(owner) => Some(Rc::new(SvgValue {
                attr: "class",
                animated: true,
                place: RefCell::new(Place::Attribute(owner.clone(), None)),
                ..detached(Text, String::new())
            })),
            Value::Object(object) => match &object.borrow().class {
                ObjectClass::Svg(value) => Some(value.clone()),
                _ => None,
            },
            _ => None,
        };
        let Some(value) = value.filter(|value| value.interface() == member.interface) else {
            return Err(self.type_error("Illegal invocation"));
        };
        let reads = member.access == Access::Get
            || matches!(member.name, "getItem" | "createSVGTransformFromMatrix")
            || matches!(value.kind, Matrix | Point) && member.access == Access::Call;
        if value.read_only && !reads {
            return self.svg_error("NoModificationAllowedError", "The object is read-only.");
        }
        let first = arguments.first().cloned().unwrap_or(Value::Undefined);
        let set = member.access == Access::Set;
        if value.animated {
            return self.animated_member(&value, member.name, set.then_some(first));
        }
        if value.kind.item().is_some() {
            return self.svg_list_member(&value, member.name, arguments);
        }
        match value.kind {
            Length => self.svg_length_member(&value, member.name, set, arguments),
            Number if set => {
                let [number] = self.svg_numbers(&[first])?;
                self.svg_write(&value, number.to_string());
                Ok(Value::Undefined)
            }
            Number => Ok(Value::Number(number_of(&self.svg_text(&value)))),
            Angle => self.svg_angle_member(&value, member.name, set, arguments),
            Transform => self.svg_transform_member(&value, member.name, arguments),
            Matrix => self.svg_matrix_member(&value, member.name, set, arguments),
            AspectRatio => self.svg_aspect_member(&value, member.name, set.then_some(first)),
            _ => self.svg_field_member(&value, member.name, set, arguments),
        }
    }

    fn animated_member(
        &mut self,
        value: &SvgValue,
        name: &str,
        set: Option<Value>,
    ) -> Result<Value, ScriptError> {
        let Some(new) = set else {
            let text = self.svg_text(value);
            return Ok(match value.kind {
                Text => Value::String(text.into()),
                Number => Value::Number(number_of(&text)),
                Whole => Value::Number(number_of(&text)),
                Boolean => Value::Bool(text == "true"),
                NumberPart(second) | WholePart(second) => {
                    let numbers = floats(&text).unwrap_or_default();
                    let place = usize::from(second).min(numbers.len().saturating_sub(1));
                    Value::Number(numbers.get(place).copied().unwrap_or_default())
                }
                Orient => Value::Number(match text.as_str() {
                    "auto" => 1.0,
                    "auto-start-reverse" => 0.0,
                    _ => 2.0,
                }),
                Enumeration(keywords) => Value::Number(
                    keywords
                        .iter()
                        .position(|keyword| *keyword == text)
                        .map_or(0.0, |index| index as f64 + 1.0),
                ),
                _ => self.svg_object(SvgValue {
                    animated: false,
                    read_only: name == "animVal",
                    ..value.clone()
                }),
            });
        };
        let text = match value.kind {
            Text => self.coerce_string(new)?,
            Whole => self.coerce_int32(new)?.to_string(),
            Boolean => new.truthy().to_string(),
            NumberPart(second) | WholePart(second) => {
                let new = match value.kind {
                    WholePart(_) => f64::from(self.coerce_int32(new)?),
                    _ => self.svg_numbers::<1>(&[new])?[0],
                };
                let mut both = floats(&self.svg_text(value)).unwrap_or_default();
                both.resize(2, both.first().copied().unwrap_or_default());
                both[usize::from(second)] = new;
                joined(&both)
            }
            Orient => match self.coerce_uint32(new)? {
                1 => "auto".to_string(),
                2 => "0".to_string(),
                other => {
                    return Err(self.type_error(format!(
                        "The enumeration value provided ({other}) is not one of its values."
                    )));
                }
            },
            Enumeration(keywords) => {
                let index = self.coerce_uint32(new)? as usize;
                match index.checked_sub(1).and_then(|index| keywords.get(index)) {
                    Some(keyword) => (*keyword).to_string(),
                    None => {
                        return Err(self.type_error(format!(
                            "The enumeration value provided ({index}) is not one of its values."
                        )));
                    }
                }
            }
            _ => {
                let [number] = self.svg_numbers(&[new])?;
                number.to_string()
            }
        };
        self.svg_write(value, text);
        Ok(Value::Undefined)
    }

    // how many user units one of a unit is where the value applies
    fn svg_unit(&self, value: &SvgValue, unit: &str) -> f64 {
        if matches!(unit, "" | "px") {
            return 1.0;
        }
        let owner = value.owner();
        if unit == "%" {
            let Some(owner) = owner else {
                return 0.0;
            };
            let (width, height) = self.svg_viewport(owner.id);
            let reference = match value.attr {
                "x" | "x1" | "x2" | "cx" | "fx" | "rx" | "dx" | "width" | "textLength" => width,
                "y" | "y1" | "y2" | "cy" | "fy" | "ry" | "dy" | "height" => height,
                _ => width.hypot(height) / std::f32::consts::SQRT_2,
            };
            return f64::from(reference) / 100.0;
        }
        let resolve = |font_size: f32| {
            crate::css::parse_length(&format!("1{unit}"))
                .and_then(|length| length.resolve(0.0, font_size))
        };
        owner
            .and_then(|owner| self.with_style(owner.id, |_, font_size| resolve(font_size)))
            .unwrap_or_else(|| resolve(0.0))
            .map_or(0.0, f64::from)
    }

    fn svg_length_member(
        &mut self,
        value: &SvgValue,
        name: &str,
        set: bool,
        arguments: &[Value],
    ) -> Result<Value, ScriptError> {
        let (number, unit) = length_parts(&self.svg_text(value)).unwrap_or_default();
        let user = number * self.svg_unit(value, &unit);
        let write = |runtime: &mut Self, number: f64, unit: &str| {
            runtime.svg_write(value, short(number) + unit);
            Ok(Value::Undefined)
        };
        let float = |number: f64| Ok(Value::Number(f64::from(number as f32)));
        match name {
            "unitType" => Ok(Value::Number(unit_type(&unit) as f64)),
            "value" if set => {
                let [new] = self.svg_numbers(arguments)?;
                let per = self.svg_unit(value, &unit);
                write(self, if per == 0.0 { 0.0 } else { new / per }, &unit)
            }
            "value" => float(user),
            "valueInSpecifiedUnits" if set => {
                let [new] = self.svg_numbers(arguments)?;
                write(self, new, &unit)
            }
            "valueInSpecifiedUnits" => float(number),
            "valueAsString" if set => {
                let text = self.coerce_string(arguments[0].clone())?;
                match length_parts(&text) {
                    Some((number, unit)) => write(self, number, &unit),
                    None => self.svg_error(
                        "SyntaxError",
                        &format!("The value provided ('{text}') is invalid."),
                    ),
                }
            }
            "valueAsString" => Ok(Value::String((short(number) + &unit).into())),
            _ => {
                let kind =
                    self.coerce_uint32(arguments.first().cloned().unwrap_or(Value::Undefined))?;
                let Some(unit) = (kind as usize)
                    .checked_sub(1)
                    .and_then(|index| UNITS.get(index))
                else {
                    return self.svg_error(
                        "NotSupportedError",
                        "Cannot set value with unknown or invalid units.",
                    );
                };
                if name == "newValueSpecifiedUnits" {
                    let [_, new] = self.svg_numbers(arguments)?;
                    return write(self, new, unit);
                }
                let per = self.svg_unit(value, unit);
                write(self, if per == 0.0 { 0.0 } else { user / per }, unit)
            }
        }
    }

    fn svg_angle_member(
        &mut self,
        value: &SvgValue,
        name: &str,
        set: bool,
        arguments: &[Value],
    ) -> Result<Value, ScriptError> {
        let (number, unit) = angle_parts(&self.svg_text(value)).unwrap_or_default();
        let degrees = number * ANGLES[unit].1;
        let write = |runtime: &mut Self, number: f64, unit: usize| {
            runtime.svg_write(value, short(number) + ANGLES[unit].0);
            Ok(Value::Undefined)
        };
        let float = |number: f64| Ok(Value::Number(f64::from(number as f32)));
        match name {
            "unitType" => Ok(Value::Number(unit as f64 + 1.0)),
            "value" if set => {
                let [new] = self.svg_numbers(arguments)?;
                write(self, new / ANGLES[unit].1, unit)
            }
            "value" => float(degrees),
            "valueInSpecifiedUnits" if set => {
                let [new] = self.svg_numbers(arguments)?;
                write(self, new, unit)
            }
            "valueInSpecifiedUnits" => float(number),
            "valueAsString" if set => {
                let text = self.coerce_string(arguments[0].clone())?;
                match angle_parts(&text) {
                    Some((number, unit)) => write(self, number, unit),
                    None => self.svg_error(
                        "SyntaxError",
                        &format!("The value provided ('{text}') is invalid."),
                    ),
                }
            }
            "valueAsString" => Ok(Value::String((short(number) + ANGLES[unit].0).into())),
            _ => {
                let kind =
                    self.coerce_uint32(arguments.first().cloned().unwrap_or(Value::Undefined))?;
                let unit = (kind as usize).wrapping_sub(1);
                if unit >= ANGLES.len() {
                    return self.svg_error(
                        "NotSupportedError",
                        "Cannot set value with unknown or invalid units.",
                    );
                }
                if name == "newValueSpecifiedUnits" {
                    let [_, new] = self.svg_numbers(arguments)?;
                    return write(self, new, unit);
                }
                write(self, degrees / ANGLES[unit].1, unit)
            }
        }
    }

    fn svg_transform_member(
        &mut self,
        value: &SvgValue,
        name: &str,
        arguments: &[Value],
    ) -> Result<Value, ScriptError> {
        let text = self.svg_text(value);
        let (function, numbers) = transform_parts(&text);
        let new = match name {
            "type" => {
                let index = TRANSFORMS.iter().position(|known| *known == function);
                return Ok(Value::Number(index.map_or(0.0, |index| index as f64 + 1.0)));
            }
            "angle" => {
                let turns = matches!(function, "rotate" | "skewX" | "skewY");
                return Ok(Value::Number(if turns { numbers[0] } else { 0.0 }));
            }
            "matrix" => {
                return Ok(self.svg_object(SvgValue {
                    kind: Matrix,
                    ..value.clone()
                }));
            }
            "setMatrix" => {
                let init = arguments.first().cloned().unwrap_or(Value::Undefined);
                matrix_text(self.svg_matrix(&init)?)
            }
            "setRotate" => match self.svg_numbers(arguments)? {
                [angle, 0.0, 0.0] => format!("rotate({angle})"),
                turn => format!("rotate({})", joined(&turn)),
            },
            "setSkewX" | "setSkewY" => {
                let [angle] = self.svg_numbers(arguments)?;
                format!("skew{}({angle})", &name[7..])
            }
            _ => {
                let pair: [f64; 2] = self.svg_numbers(arguments)?;
                let function = if name == "setScale" {
                    "scale"
                } else {
                    "translate"
                };
                format!("{function}({})", joined(&pair))
            }
        };
        self.svg_write(value, new);
        Ok(Value::Undefined)
    }

    fn svg_matrix_member(
        &mut self,
        value: &SvgValue,
        name: &str,
        set: bool,
        arguments: &[Value],
    ) -> Result<Value, ScriptError> {
        let mut matrix = transform_matrix(&self.svg_text(value));
        if let Some(index) = MATRIX_FIELDS.iter().position(|field| *field == name) {
            if set {
                [matrix[index]] = self.svg_numbers(arguments)?;
                self.svg_write(value, matrix_text(matrix));
            }
            return Ok(if set {
                Value::Undefined
            } else {
                Value::Number(matrix[index])
            });
        }
        let turn = |angle: f64| {
            let (sin, cos) = angle.sin_cos();
            [cos, sin, -sin, cos, 0.0, 0.0]
        };
        let by = match name {
            "flipX" => [-1.0, 0.0, 0.0, 1.0, 0.0, 0.0],
            "flipY" => [1.0, 0.0, 0.0, -1.0, 0.0, 0.0],
            "inverse" => {
                let [a, b, c, d, e, f] = matrix;
                let area = a * d - b * c;
                if area == 0.0 || !area.is_finite() {
                    return self.svg_error("InvalidStateError", "The matrix is not invertible.");
                }
                return Ok(self.svg_matrix_value([
                    d / area,
                    -b / area,
                    -c / area,
                    a / area,
                    (c * f - d * e) / area,
                    (b * e - a * f) / area,
                ]));
            }
            "multiply" => {
                let other = arguments.first().cloned().unwrap_or(Value::Undefined);
                self.svg_matrix(&other)?
            }
            "translate" => {
                let [x, y] = self.svg_numbers(arguments)?;
                [1.0, 0.0, 0.0, 1.0, x, y]
            }
            "scale" => {
                let [scale] = self.svg_numbers(arguments)?;
                [scale, 0.0, 0.0, scale, 0.0, 0.0]
            }
            "scaleNonUniform" => {
                let [x, y] = self.svg_numbers(arguments)?;
                [x, 0.0, 0.0, y, 0.0, 0.0]
            }
            "rotateFromVector" => {
                let [x, y]: [f64; 2] = self.svg_numbers(arguments)?;
                if x == 0.0 || y == 0.0 {
                    return self.svg_error("InvalidAccessError", "Arguments cannot be zero.");
                }
                turn(y.atan2(x))
            }
            _ => {
                let [angle]: [f64; 1] = self.svg_numbers(arguments)?;
                let angle = angle.to_radians();
                match name {
                    "rotate" => turn(angle),
                    "skewX" => [1.0, 0.0, angle.tan(), 1.0, 0.0, 0.0],
                    _ => [1.0, angle.tan(), 0.0, 1.0, 0.0, 0.0],
                }
            }
        };
        Ok(self.svg_matrix_value(times(matrix, by)))
    }

    fn svg_aspect_member(
        &mut self,
        value: &SvgValue,
        name: &str,
        set: Option<Value>,
    ) -> Result<Value, ScriptError> {
        let text = self.svg_text(value);
        let align = ALIGNS
            .iter()
            .position(|align| text.split_whitespace().next() == Some(align))
            .unwrap_or(5);
        let slice = usize::from(text.split_whitespace().nth(1) == Some("slice"));
        let Some(new) = set else {
            let index = if name == "align" { align } else { slice };
            return Ok(Value::Number(index as f64 + 1.0));
        };
        let new = (self.coerce_uint32(new)? as usize).wrapping_sub(1);
        let (align, slice) = if name == "align" {
            (new, slice)
        } else {
            (align, new)
        };
        if align >= ALIGNS.len() || slice > 1 {
            return self.svg_error("NotSupportedError", "The value provided is invalid.");
        }
        let fit = ["meet", "slice"][slice];
        self.svg_write(value, format!("{} {fit}", ALIGNS[align]));
        Ok(Value::Undefined)
    }

    // the fields of a point or a rect
    fn svg_field_member(
        &mut self,
        value: &SvgValue,
        name: &str,
        set: bool,
        arguments: &[Value],
    ) -> Result<Value, ScriptError> {
        let mut fields = floats(&self.svg_text(value)).unwrap_or_default();
        fields.resize(if value.kind == Point { 2 } else { 4 }, 0.0);
        if name == "matrixTransform" {
            let init = arguments.first().cloned().unwrap_or(Value::Undefined);
            let [a, b, c, d, e, f] = self.svg_matrix(&init)?;
            let (x, y) = (fields[0], fields[1]);
            let point = (a * x + c * y + e, b * x + d * y + f);
            return Ok(self.svg_point_value((point.0 as f32, point.1 as f32)));
        }
        let index = RECT_FIELDS
            .iter()
            .position(|field| *field == name)
            .unwrap_or_default();
        if !set {
            return Ok(Value::Number(fields[index]));
        }
        [fields[index]] = self.svg_numbers(arguments)?;
        self.svg_write(value, joined(&fields));
        Ok(Value::Undefined)
    }

    fn svg_list_member(
        &mut self,
        list: &SvgValue,
        name: &str,
        arguments: &[Value],
    ) -> Result<Value, ScriptError> {
        let mut items = self.svg_items(list);
        let first = arguments.first().cloned().unwrap_or(Value::Undefined);
        let at = match name {
            "length" | "numberOfItems" => return Ok(Value::Number(items.len() as f64)),
            "createSVGTransformFromMatrix" => return self.svg_transform_from(&first),
            "clear" => {
                self.svg_write_items(list, &[]);
                return Ok(Value::Undefined);
            }
            "consolidate" => {
                if items.is_empty() {
                    return Ok(Value::Null);
                }
                let matrix = items
                    .iter()
                    .map(|item| transform_matrix(item))
                    .fold(svg::IDENTITY.map(f64::from), times);
                items = vec![matrix_text(matrix)];
                self.svg_write_items(list, &items);
                return Ok(self.svg_item(list, 0, items.remove(0)));
            }
            "getItem" | "removeItem" => self.coerce_uint32(first.clone())? as usize,
            "insertItemBefore" | "replaceItem" => {
                let index = arguments.get(1).cloned().unwrap_or(Value::Undefined);
                self.coerce_uint32(index)? as usize
            }
            "initialize" => {
                items.clear();
                0
            }
            _ => items.len(),
        };
        if matches!(name, "getItem" | "removeItem" | "replaceItem") && at >= items.len() {
            return self.svg_error(
                "IndexSizeError",
                &format!(
                    "The index provided ({at}) is greater than or equal to the maximum bound ({}).",
                    items.len()
                ),
            );
        }
        if name == "getItem" {
            return Ok(self.svg_item(list, at, items.swap_remove(at)));
        }
        if name == "removeItem" {
            let text = items.remove(at);
            self.svg_write_items(list, &items);
            return Ok(match list.kind.item() {
                Some(kind) if kind != Text => self.svg_detached(kind, text),
                _ => Value::String(text.into()),
            });
        }
        let at = at.min(items.len());
        let item = if list.kind == Texts {
            None
        } else {
            let item = match &first {
                Value::Object(object) => match &object.borrow().class {
                    ObjectClass::Svg(item) if Some(item.kind) == list.kind.item() => {
                        Some(item.clone())
                    }
                    _ => None,
                },
                _ => None,
            };
            if item.is_none() {
                return Err(self.type_error("parameter 1 is not of the list's item type."));
            }
            item
        };
        let text = match &item {
            Some(item) => self.svg_text(item),
            None => self.coerce_string(first.clone())?,
        };
        if name == "replaceItem" {
            items[at] = text;
        } else {
            items.insert(at, text);
        }
        self.svg_write_items(list, &items);
        // an item no list holds yet joins this one, so changing it later changes the attribute
        if let (Some(item), Some(owner)) = (&item, list.owner())
            && item.owner().is_none()
        {
            let attr = list.attr;
            return Ok(self.svg_adopt(&first, item, attr, owner, at));
        }
        Ok(self.svg_item(list, at, items.swap_remove(at)))
    }

    fn svg_adopt(
        &self,
        object: &Value,
        item: &SvgValue,
        attr: &'static str,
        owner: ElementHandle,
        index: usize,
    ) -> Value {
        if let Value::Object(object) = object {
            object
                .borrow_mut()
                .set_class(ObjectClass::Svg(Rc::new(SvgValue {
                    attr,
                    place: RefCell::new(Place::Attribute(owner, Some(index))),
                    ..item.clone()
                })));
        }
        object.clone()
    }

    fn svg_write_items(&mut self, list: &SvgValue, items: &[String]) {
        let Some(owner) = list.owner() else {
            return;
        };
        if items.is_empty() {
            self.remove_element_attribute(&owner, list.attr);
            return;
        }
        let text = match (list.kind, list.attr) {
            (Texts, "systemLanguage") => items.join(", "),
            (Texts, _) => items.join(" "),
            _ => shortened(&items.join(" ")),
        };
        self.set_element_attribute(&owner, list.attr, text);
    }

    fn svg_transform_from(&mut self, init: &Value) -> Result<Value, ScriptError> {
        let matrix = self.svg_matrix(init)?;
        Ok(self.svg_detached(Transform, matrix_text(matrix)))
    }

    // the nearest svg element a node is inside
    fn svg_ancestor(&self, node: NodeId) -> Option<NodeId> {
        let document = self.document.borrow();
        document
            .ancestors(node)
            .take_while(|id| {
                document
                    .element(*id)
                    .is_some_and(|element| element.namespace == crate::dom::Namespace::Svg)
            })
            .find(|id| is_svg_root(&document, *id))
    }

    // the size percentages on an element are taken of
    pub(super) fn svg_viewport(&self, node: NodeId) -> (f32, f32) {
        let Some(holder) = self.svg_ancestor(node) else {
            return self.svg_content_size(node);
        };
        let view = self
            .document
            .borrow()
            .element(holder)
            .and_then(svg::view_box)
            .filter(|view| view.2 > 0.0 && view.3 > 0.0);
        view.map_or_else(|| self.svg_size(holder), |view| (view.2, view.3))
    }

    // the size of an svg element's own viewport
    fn svg_size(&self, node: NodeId) -> (f32, f32) {
        if self.svg_ancestor(node).is_none() {
            return self.svg_content_size(node);
        }
        let side = |attr| self.svg_length(node, attr, "100%");
        (side("width"), side("height"))
    }

    fn svg_content_size(&self, node: NodeId) -> (f32, f32) {
        let Some((_, scene)) = self.svg_scene(node) else {
            return (0.0, 0.0);
        };
        let zoom = self.with_style(node, |style, _| style.zoom).unwrap_or(1.0);
        (scene.viewport.2 / zoom, scene.viewport.3 / zoom)
    }

    fn svg_length(&self, node: NodeId, attr: &'static str, default: &'static str) -> f32 {
        let value = SvgValue {
            attr,
            default,
            place: RefCell::new(Place::Attribute(self.node_handle(node), None)),
            ..detached(Length, String::new())
        };
        let (number, unit) = length_parts(&self.svg_text(&value)).unwrap_or_default();
        (number * self.svg_unit(&value, &unit)) as f32
    }

    // getCTM up to the nearest viewport, or getScreenCTM up to the window
    fn svg_space(&self, node: NodeId, screen: bool) -> Affine {
        let Some((root, scene)) = self.svg_scene(node) else {
            return svg::IDENTITY;
        };
        let holder = self.svg_ancestor(node);
        let zoom = self.with_style(root, |style, _| style.zoom).unwrap_or(1.0);
        let inner = holder.filter(|_| is_svg_root(&self.document.borrow(), node));
        let inner = inner.map(|_| {
            let at = (
                self.svg_length(node, "x", "0"),
                self.svg_length(node, "y", "0"),
            );
            (at, self.svg_size(node))
        });
        let document = self.document.borrow();
        let mut own = scene.user_space(&document, node);
        if let Some((at, size)) = inner
            && let Some(view) = document
                .element(node)
                .and_then(|element| svg::viewport_transform(element, size))
        {
            own = svg::multiply(own, svg::multiply(svg::translation(at.0, at.1), view));
        }
        if screen {
            drop(document);
            let Some(geometry) = self.node_boxes(root).first().copied() else {
                return own;
            };
            let placed = svg::multiply(svg::translation(geometry.rect.x, geometry.rect.y), own);
            return geometry
                .transform
                .map_or(placed, |matrix| svg::multiply(matrix.flat(), placed));
        }
        let outer = match holder {
            Some(holder) if holder != root => scene.user_space(&document, holder),
            _ => [zoom, 0.0, 0.0, zoom, scene.viewport.0, scene.viewport.1],
        };
        svg::invert(outer).map_or(own, |outer| svg::multiply(outer, own))
    }

    fn svg_outline(&self, node: NodeId) -> Option<Rc<[svg::Segment]>> {
        let viewport = self.svg_viewport(node);
        self.with_style(node, |_, font_size| {
            svg::outline(self.document.borrow().element(node)?, viewport, font_size)
        })?
    }

    // the members of svg elements that aren't views of one attribute
    pub(super) fn svg_element_member(
        &mut self,
        name: &str,
        handle: &ElementHandle,
        arguments: &[Value],
    ) -> Result<Value, ScriptError> {
        let node = handle.id;
        let first = arguments.first().cloned().unwrap_or(Value::Undefined);
        let element = |runtime: &Self, node: Option<NodeId>| {
            node.map_or(Value::Null, |node| runtime.node_value(node))
        };
        Ok(match name {
            "ownerSVGElement" | "viewportElement" | "nearestViewportElement" => {
                element(self, self.svg_ancestor(node))
            }
            "farthestViewportElement" => {
                let last =
                    std::iter::successors(self.svg_ancestor(node), |svg| self.svg_ancestor(*svg))
                        .last();
                element(self, last)
            }
            "getBBox" => self
                .in_frame(node, |rt| rt.svg_bounding_box(node))
                .unwrap_or_else(|| self.svg_bounding_box(node)),
            "getCTM" | "getScreenCTM" => {
                let space = self.svg_space(node, name == "getScreenCTM");
                self.svg_matrix_value(space.map(f64::from))
            }
            "getTotalLength" => {
                let outline = self.svg_outline(node).unwrap_or_default();
                Value::Number(f64::from(svg::point_along(&outline, 0.0).0))
            }
            "getPointAtLength" => {
                let [distance] = self.svg_numbers(arguments)?;
                let outline = self.svg_outline(node).unwrap_or_default();
                self.svg_point_value(svg::point_along(&outline, distance as f32).1)
            }
            "isPointInFill" | "isPointInStroke" => {
                let point = self.svg_point(&first)?;
                let outline = self.svg_outline(node).unwrap_or_default();
                let viewport = self.svg_viewport(node);
                let hit = self.with_style(node, |style, font_size| {
                    if name == "isPointInFill" {
                        svg::path_contains(&outline, style.svg.even_odd, point)
                    } else {
                        svg::stroke_contains(&outline, style, viewport, font_size, point)
                    }
                });
                Value::Bool(hit.unwrap_or(false))
            }
            "getElementById" => {
                let id = self.coerce_string(first)?;
                let found = {
                    let document = self.document.borrow();
                    document.descendants(node).find(|&inside| {
                        inside != node
                            && document
                                .element(inside)
                                .is_some_and(|element| element.attr("id") == Some(id.as_str()))
                    })
                };
                element(self, found)
            }
            "setStdDeviation" => {
                let deviations: [f64; 2] = self.svg_numbers(arguments)?;
                self.set_element_attribute(handle, "stdDeviation", joined(&deviations));
                Value::Undefined
            }
            "setOrientToAuto" => {
                self.set_element_attribute(handle, "orient", "auto".to_string());
                Value::Undefined
            }
            "setOrientToAngle" => {
                let angle = match &first {
                    Value::Object(object) => match &object.borrow().class {
                        ObjectClass::Svg(value) if value.kind == Angle => Some(value.clone()),
                        _ => None,
                    },
                    _ => None,
                };
                let Some(angle) = angle else {
                    return Err(self.type_error(
                        "Failed to execute 'setOrientToAngle' on 'SVGMarkerElement': parameter 1 is not of type 'SVGAngle'.",
                    ));
                };
                let text = self.svg_text(&angle);
                self.set_element_attribute(handle, "orient", text);
                Value::Undefined
            }
            "animationsPaused" | "beginElement" | "beginElementAt" | "endElement"
            | "endElementAt" | "getCurrentTime" | "getSimpleDuration" | "getStartTime"
            | "pauseAnimations" | "setCurrentTime" | "targetElement" | "unpauseAnimations" => {
                self.smil_member(name, handle, arguments)?
            }
            "createSVGAngle" => self.svg_detached(Angle, "0".to_string()),
            "createSVGNumber" => self.svg_detached(Number, "0".to_string()),
            "createSVGLength" => self.svg_detached(Length, "0".to_string()),
            "createSVGPoint" => self.svg_point_value((0.0, 0.0)),
            "createSVGRect" => self.svg_rect_value([0.0; 4]),
            "createSVGMatrix" => self.svg_matrix_value(svg::IDENTITY.map(f64::from)),
            "createSVGTransform" => self.svg_transform_from(&Value::Undefined)?,
            "createSVGTransformFromMatrix" => self.svg_transform_from(&first)?,
            // redrawing is never held back, so there is a handle to give and nothing to release
            "suspendRedraw" => Value::Number(1.0),
            "unsuspendRedraw" | "unsuspendRedrawAll" | "forceRedraw" => Value::Undefined,
            _ => return self.svg_text_member(name, node, arguments),
        })
    }

    fn svg_text_member(
        &mut self,
        name: &str,
        node: NodeId,
        arguments: &[Value],
    ) -> Result<Value, ScriptError> {
        let scene = self.svg_scene(node);
        let characters = scene.as_ref().map_or(&[][..], |(_, s)| s.characters(node));
        let advance =
            |run: &[svg::Character]| Value::Number(f64::from(svg::Character::length(run)));
        let first = arguments.first().cloned().unwrap_or(Value::Undefined);
        match name {
            "getNumberOfChars" => return Ok(Value::Number(characters.len() as f64)),
            "getComputedTextLength" => return Ok(advance(characters)),
            "getCharNumAtPosition" => {
                let (x, y) = self.svg_point(&first)?;
                let hit = characters.iter().rposition(|c| c.contains((x, y)));
                return Ok(Value::Number(hit.map_or(-1.0, |index| index as f64)));
            }
            _ => {}
        }
        let index = self.coerce_uint32(first)? as usize;
        let Some(character) = characters.get(index) else {
            return self.svg_error(
                "IndexSizeError",
                &format!(
                    "The charnum provided ({index}) is greater than or equal to the maximum bound ({}).",
                    characters.len()
                ),
            );
        };
        Ok(match name {
            "getSubStringLength" => {
                let count = arguments.get(1).cloned().unwrap_or(Value::Undefined);
                let count = self.coerce_uint32(count)? as usize;
                let end = index.saturating_add(count).min(characters.len());
                advance(&characters[index..end])
            }
            "getStartPositionOfChar" => self.svg_point_value(character.point(0.0)),
            "getEndPositionOfChar" => self.svg_point_value(character.point(character.advance)),
            "getExtentOfChar" => {
                let [left, top, right, bottom] = character.extent();
                self.svg_rect_value([left, top, right - left, bottom - top])
            }
            _ => Value::Number(f64::from(character.degrees())),
        })
    }
}

fn number_of(text: &str) -> f64 {
    let text = text.trim();
    let number = match text.strip_suffix('%') {
        Some(percent) => percent.parse::<f64>().map(|percent| percent / 100.0),
        None => text.parse(),
    };
    f64::from(number.unwrap_or_default() as f32)
}

fn empty_item(kind: SvgKind) -> &'static str {
    match kind {
        Point => "0 0",
        Transform | Matrix => "matrix(1 0 0 1 0 0)",
        _ => "0",
    }
}

#[cfg(test)]
mod tests {
    use crate::script::html_dom::tests::seen;

    #[test]
    fn svg_filter_marker_and_other_elements_reflect_their_attributes() {
        assert_eq!(
            seen(
                "<svg id=s><filter><feGaussianBlur id=b stdDeviation=\"3 4\" in=SourceAlpha></feGaussianBlur><feTurbulence id=t type=fractalNoise baseFrequency=.5 numOctaves=2></feTurbulence><feConvolveMatrix id=c order=5 preserveAlpha=true kernelMatrix=\"1 2 3\"></feConvolveMatrix><feBlend id=l mode=color-dodge></feBlend><feFuncR id=r type=table tableValues=\"0 1\"></feFuncR></filter><marker id=m orient=45 markerWidth=6></marker><clipPath id=p transform=\"scale(2)\"></clipPath></svg>",
                r#"
                $("b") instanceof SVGFEGaussianBlurElement, $("b").stdDeviationX.baseVal, $("b").stdDeviationY.baseVal, $("b").in1.baseVal, $("b").width.baseVal.valueAsString,
                $("t").type.baseVal, $("t").baseFrequencyY.baseVal, $("t").numOctaves.baseVal, $("t").stitchTiles.baseVal, SVGFETurbulenceElement.SVG_TURBULENCE_TYPE_TURBULENCE,
                $("c").orderX.baseVal, $("c").preserveAlpha.baseVal, $("c").kernelMatrix.baseVal.numberOfItems, $("l").mode.baseVal === SVGFEBlendElement.SVG_FEBLEND_MODE_COLOR_DODGE,
                $("r") instanceof SVGComponentTransferFunctionElement, $("r").tableValues.baseVal.getItem(1).value, $("r").slope.baseVal,
                $("m").orientType.baseVal, $("m").orientAngle.baseVal.value, $("m").markerWidth.baseVal.value, $("m").markerUnits.baseVal,
                ($("m").setOrientToAuto(), $("m").getAttribute("orient")), $("m").orientType.baseVal,
                (globalThis.a = $("s").createSVGAngle(), a.newValueSpecifiedUnits(3, Math.PI), Math.round(a.value)), a.unitType,
                $("p") instanceof SVGGraphicsElement, $("p").transform.baseVal.numberOfItems,
                ["view", "script", "metadata", "desc", "set", "mpath", "animateTransform"].map(n => document.createElementNS("http://www.w3.org/2000/svg", n).constructor.name)
                "#,
            ),
            "true|3|4|SourceAlpha|100%|1|0.5|2|2|2|5|true|3|true|true|1|1|2|45|6|2|auto|1|180|3|false|1|SVGViewElement,SVGScriptElement,SVGMetadataElement,SVGDescElement,SVGSetElement,SVGMPathElement,SVGAnimateTransformElement"
        );
    }
}
