// CSS transform functions and the 4x4 matrices they resolve to; points map through
// homogeneous coordinates, so perspective flattens onto the page like a projected plane

use crate::border::{CornerLengths, SQUARE_CORNERS};
use crate::css::{Length, parse_length, split_top_level, split_words};
use crate::layout::{CornerRadii, Rect};
use std::cell::RefCell;
use std::f32::consts::{FRAC_PI_2, PI, TAU};
use std::num::NonZeroU32;
use std::rc::Rc;

// column-major, so `m[column * 4 + row]` as in CSS matrix3d()
#[derive(Clone, Copy, Debug, PartialEq)]
pub(crate) struct Matrix(pub(crate) [f32; 16]);

impl Matrix {
    pub(crate) const IDENTITY: Self = Self([
        1.0, 0.0, 0.0, 0.0, 0.0, 1.0, 0.0, 0.0, 0.0, 0.0, 1.0, 0.0, 0.0, 0.0, 0.0, 1.0,
    ]);

    fn at(&self, row: usize, column: usize) -> f32 {
        self.0[column * 4 + row]
    }

    pub(crate) fn multiply(&self, other: &Self) -> Self {
        let mut output = [0.0_f32; 16];
        for column in 0..4 {
            for row in 0..4 {
                output[column * 4 + row] = (0..4)
                    .map(|index| self.at(row, index) * other.at(index, column))
                    .sum();
            }
        }
        Self(output)
    }

    pub(crate) fn translate(x: f32, y: f32, z: f32) -> Self {
        let mut matrix = Self::IDENTITY;
        matrix.0[12] = x;
        matrix.0[13] = y;
        matrix.0[14] = z;
        matrix
    }

    fn scale(x: f32, y: f32, z: f32) -> Self {
        let mut matrix = Self::IDENTITY;
        matrix.0[0] = x;
        matrix.0[5] = y;
        matrix.0[10] = z;
        matrix
    }

    // rotation about a unit axis, clockwise on screen for positive z angles as CSS requires
    fn rotate(axis: (f32, f32, f32), angle: f32) -> Self {
        let length = (axis.0 * axis.0 + axis.1 * axis.1 + axis.2 * axis.2).sqrt();
        if length == 0.0 || !length.is_finite() {
            return Self::IDENTITY;
        }
        let (x, y, z) = (axis.0 / length, axis.1 / length, axis.2 / length);
        let (sine, cosine) = turn(angle);
        let inverse = 1.0 - cosine;
        Self([
            x * x + cosine * (1.0 - x * x),
            y * x * inverse + z * sine,
            z * x * inverse - y * sine,
            0.0,
            x * y * inverse - z * sine,
            y * y + cosine * (1.0 - y * y),
            z * y * inverse + x * sine,
            0.0,
            x * z * inverse + y * sine,
            y * z * inverse - x * sine,
            z * z + cosine * (1.0 - z * z),
            0.0,
            0.0,
            0.0,
            0.0,
            1.0,
        ])
    }

    fn skew(x: f32, y: f32) -> Self {
        let mut matrix = Self::IDENTITY;
        matrix.0[4] = x.tan();
        matrix.0[1] = y.tan();
        matrix
    }

    pub(crate) fn perspective(distance: f32) -> Self {
        let mut matrix = Self::IDENTITY;
        if distance > 0.0 {
            matrix.0[11] = -1.0 / distance;
        }
        matrix
    }

    fn affine(a: f32, b: f32, c: f32, d: f32, e: f32, f: f32) -> Self {
        Self([
            a, b, 0.0, 0.0, c, d, 0.0, 0.0, 0.0, 0.0, 1.0, 0.0, e, f, 0.0, 1.0,
        ])
    }

    // the same transform applied about a point instead of the coordinate origin
    pub(crate) fn about(&self, x: f32, y: f32) -> Self {
        Self::translate(x, y, 0.0)
            .multiply(self)
            .multiply(&Self::translate(-x, -y, 0.0))
    }

    pub(crate) fn is_identity(&self) -> bool {
        self.0
            .iter()
            .zip(Self::IDENTITY.0)
            .all(|(value, identity)| (value - identity).abs() < 1e-6)
    }

    pub(crate) fn leaves_plane_in_place(&self) -> bool {
        self.flattened() == Self::IDENTITY.flattened()
    }

    // the x and y offset when the matrix does nothing but move the plane
    pub(crate) fn translation(&self) -> Option<(f32, f32)> {
        let mut rest = *self;
        rest.0[12] = 0.0;
        rest.0[13] = 0.0;
        rest.is_identity().then_some((self.0[12], self.0[13]))
    }

    // the factor and the offset when all the matrix does is scale the plane evenly and move it
    pub(crate) fn even_scale(&self) -> Option<(f32, (f32, f32))> {
        let [factor, skew_y, _, back_x, skew_x, other, _, back_y, ..] = self.0;
        let near = |one: f32, other: f32| (one - other).abs() < 1e-6;
        let even = factor > 0.0
            && near(factor, other)
            && [skew_x, skew_y, back_x, back_y]
                .iter()
                .all(|&it| near(it, 0.0))
            && near(self.0[15], 1.0);
        even.then_some((factor, (self.0[12], self.0[13])))
    }

    // maps a point on the z = 0 plane; None when it lands behind the viewer
    pub(crate) fn map_point(&self, x: f32, y: f32) -> Option<(f32, f32)> {
        self.map_point_z(x, y).map(|(px, py, _)| (px, py))
    }

    // maps a point on z = 0 to projected (x, y, z); larger z is closer to the viewer
    pub(crate) fn map_point_z(&self, x: f32, y: f32) -> Option<(f32, f32, f32)> {
        let w = self.at(3, 0) * x + self.at(3, 1) * y + self.at(3, 3);
        if w <= 1e-6 {
            return None;
        }
        Some((
            (self.at(0, 0) * x + self.at(0, 1) * y + self.at(0, 3)) / w,
            (self.at(1, 0) * x + self.at(1, 1) * y + self.at(1, 3)) / w,
            (self.at(2, 0) * x + self.at(2, 1) * y + self.at(2, 3)) / w,
        ))
    }

    // the 2d part, as a b c d e f
    pub(crate) fn flat(&self) -> [f32; 6] {
        [0, 1, 4, 5, 12, 13].map(|index| self.0[index])
    }

    // the plane-to-plane map that a flattened element applies: drops z, keeps x, y and w
    pub(crate) fn flattened(&self) -> [f32; 9] {
        [
            self.at(0, 0),
            self.at(0, 1),
            self.at(0, 3),
            self.at(1, 0),
            self.at(1, 1),
            self.at(1, 3),
            self.at(3, 0),
            self.at(3, 1),
            self.at(3, 3),
        ]
    }

    // finds the point on the element plane that projects onto a screen point
    pub(crate) fn unmap_point(&self, x: f32, y: f32) -> Option<(f32, f32)> {
        self.unmapping()?.point(x, y)
    }

    // the same for many points
    pub(crate) fn unmapping(&self) -> Option<Unmapping> {
        let mut inverse = invert3(self.flattened())?;
        let depth = [self.at(3, 0), self.at(3, 1), self.at(3, 3)];
        let flat = depth[0] == 0.0 && depth[1] == 0.0;
        if flat {
            if depth[2] <= 1e-6 {
                return None;
            }
            let w = inverse[8];
            inverse = inverse.map(|value| value / w);
        }
        Some(Unmapping {
            inverse,
            depth,
            flat,
        })
    }

    // largest stretch along either screen axis, which sets the resolution a layer needs
    pub(crate) fn max_scale(&self) -> f32 {
        let column = |index: usize| (self.at(0, index).powi(2) + self.at(1, index).powi(2)).sqrt();
        column(0).max(column(1))
    }

    // whether lines along the axes of the plane stay along those of the screen
    pub(crate) fn keeps_axes(&self) -> bool {
        let along = [self.at(0, 0), self.at(1, 1)];
        let across = [self.at(0, 1), self.at(1, 0)];
        [along, across]
            .iter()
            .any(|parts| parts.iter().all(|part| part.abs() < 1e-6))
    }

    // the back face shows when m33 of the 4x4 inverse is negative, which holds under
    // perspective and off-origin transforms while separating a turn about y from a 2d mirror
    pub(crate) fn shows_back(&self) -> bool {
        let determinant = self.determinant();
        let cofactor = det3(self.flattened());
        determinant.abs() > 1e-12
            && determinant.is_finite()
            && cofactor.is_finite()
            && cofactor / determinant < 0.0
    }

    fn determinant(&self) -> f32 {
        let m = |row, col| self.at(row, col);
        let sub = |c0, c1, c2| {
            det3([
                m(1, c0),
                m(1, c1),
                m(1, c2),
                m(2, c0),
                m(2, c1),
                m(2, c2),
                m(3, c0),
                m(3, c1),
                m(3, c2),
            ])
        };
        m(0, 0) * sub(1, 2, 3) - m(0, 1) * sub(0, 2, 3) + m(0, 2) * sub(0, 1, 3)
            - m(0, 3) * sub(0, 1, 2)
    }
}

pub(crate) struct Unmapping {
    inverse: [f32; 9],
    depth: [f32; 3],
    // nothing of the plane is nearer than the rest, which leaves no point to divide by its depth
    flat: bool,
}

impl Unmapping {
    // the rows of the inverse where it is the same everywhere, as it is without perspective
    pub(crate) fn plane(&self) -> Option<[f32; 6]> {
        self.flat
            .then(|| std::array::from_fn(|at| self.inverse[at]))
    }

    #[inline(always)]
    pub(crate) fn point(&self, x: f32, y: f32) -> Option<(f32, f32)> {
        let inverse = &self.inverse;
        if self.flat {
            return Some((
                inverse[0] * x + inverse[1] * y + inverse[2],
                inverse[3] * x + inverse[4] * y + inverse[5],
            ));
        }
        let w = inverse[6] * x + inverse[7] * y + inverse[8];
        if w.abs() <= 1e-9 {
            return None;
        }
        let local = (
            (inverse[0] * x + inverse[1] * y + inverse[2]) / w,
            (inverse[3] * x + inverse[4] * y + inverse[5]) / w,
        );
        // the forward map must also land in front of the viewer
        let depth = self.depth[0] * local.0 + self.depth[1] * local.1 + self.depth[2];
        (depth > 1e-6).then_some(local)
    }
}

fn det3(m: [f32; 9]) -> f32 {
    m[0] * (m[4] * m[8] - m[5] * m[7]) - m[1] * (m[3] * m[8] - m[5] * m[6])
        + m[2] * (m[3] * m[7] - m[4] * m[6])
}

fn invert3(m: [f32; 9]) -> Option<[f32; 9]> {
    let cofactor = [
        m[4] * m[8] - m[5] * m[7],
        m[2] * m[7] - m[1] * m[8],
        m[1] * m[5] - m[2] * m[4],
        m[5] * m[6] - m[3] * m[8],
        m[0] * m[8] - m[2] * m[6],
        m[2] * m[3] - m[0] * m[5],
        m[3] * m[7] - m[4] * m[6],
        m[1] * m[6] - m[0] * m[7],
        m[0] * m[4] - m[1] * m[3],
    ];
    let determinant = m[0] * cofactor[0] + m[1] * cofactor[3] + m[2] * cofactor[6];
    if determinant.abs() < 1e-9 || !determinant.is_finite() {
        return None;
    }
    Some(cofactor.map(|value| value / determinant))
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub(crate) enum TransformOp {
    Translate(Length, Length, Length),
    Scale(f32, f32, f32),
    Rotate(f32, f32, f32, f32),
    Skew(f32, f32),
    Perspective(f32),
    Matrix(Matrix),
}

impl TransformOp {
    // percentages in translations refer to the border box
    pub(crate) fn matrix(&self, width: f32, height: f32, font_size: f32) -> Matrix {
        match *self {
            Self::Translate(x, y, z) => Matrix::translate(
                x.resolve(width, font_size).unwrap_or(0.0),
                y.resolve(height, font_size).unwrap_or(0.0),
                z.resolve(0.0, font_size).unwrap_or(0.0),
            ),
            Self::Scale(x, y, z) => Matrix::scale(x, y, z),
            Self::Rotate(x, y, z, angle) => Matrix::rotate((x, y, z), angle),
            Self::Skew(x, y) => Matrix::skew(x, y),
            Self::Perspective(distance) => Matrix::perspective(distance),
            Self::Matrix(matrix) => matrix,
        }
    }
}

// a parsed function list kept outside the copyable computed style
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub(crate) struct TransformList {
    id: u32,
    pub(crate) has_depth: bool,
}

thread_local! {
    static TRANSFORM_LISTS: RefCell<crate::intern::Table<[TransformOp]>> =
        RefCell::new(crate::intern::Table::new());
}

impl TransformList {
    pub(crate) fn parse(value: &str) -> Option<Self> {
        let (ops, has_depth) = parse_operations(value)?;
        Some(Self::intern(value.trim(), ops, has_depth))
    }

    pub(crate) fn individual(source: &str, op: TransformOp) -> Self {
        let has_depth = match &op {
            TransformOp::Translate(_, _, z) => *z != Length::px(0.0),
            TransformOp::Scale(_, _, z) => *z != 1.0,
            TransformOp::Rotate(x, y, ..) => *x != 0.0 || *y != 0.0,
            _ => false,
        };
        Self::intern(source, vec![op], has_depth)
    }

    fn intern(source: &str, ops: Vec<TransformOp>, has_depth: bool) -> Self {
        let id = TRANSFORM_LISTS.with(|lists| lists.borrow_mut().insert(source, ops.into()));
        Self { id, has_depth }
    }

    pub(crate) fn ops(self) -> Rc<[TransformOp]> {
        TRANSFORM_LISTS
            .with(|lists| lists.borrow().get(self.id))
            .unwrap_or_else(|| Rc::from(Vec::new()))
    }

    pub(crate) fn matrix(self, width: f32, height: f32, font_size: f32) -> Matrix {
        self.ops().iter().fold(Matrix::IDENTITY, |matrix, op| {
            matrix.multiply(&op.matrix(width, height, font_size))
        })
    }
}

// the sine and cosine of an angle, exact at quarter turns as browsers report them
pub(crate) fn turn(angle: f32) -> (f32, f32) {
    let quarters = angle / std::f32::consts::FRAC_PI_2;
    let whole = quarters.round();
    if (quarters - whole).abs() > 2.0 * f32::EPSILON * whole.abs() {
        return angle.sin_cos();
    }
    match whole.rem_euclid(4.0) {
        1.0 => (1.0, 0.0),
        2.0 => (0.0, -1.0),
        3.0 => (-1.0, 0.0),
        _ => (0.0, 1.0),
    }
}

pub(crate) fn parse_angle(value: &str) -> Option<f32> {
    let trimmed = value.trim();
    if trimmed.as_bytes().contains(&b'(') {
        return crate::css::math::eval_angle_rad(trimmed);
    }
    let value = trimmed.to_ascii_lowercase();
    let (number, factor) = if let Some(number) = value.strip_suffix("deg") {
        (number, std::f32::consts::PI / 180.0)
    } else if let Some(number) = value.strip_suffix("grad") {
        (number, std::f32::consts::PI / 200.0)
    } else if let Some(number) = value.strip_suffix("rad") {
        (number, 1.0)
    } else if let Some(number) = value.strip_suffix("turn") {
        (number, std::f32::consts::TAU)
    } else if value == "0" {
        ("0", 0.0)
    } else {
        return None;
    };
    let angle = number.trim().parse::<f32>().ok()? * factor;
    angle.is_finite().then_some(angle)
}

fn parse_number(value: &str) -> Option<f32> {
    let value = value.trim();
    if value.as_bytes().contains(&b'(') {
        return crate::css::math::eval_number(value)
            .or_else(|| crate::css::math::eval_percentage(value).map(|p| p / 100.0));
    }
    let number = match value.strip_suffix('%') {
        Some(percent) => percent.trim().parse::<f32>().ok()? / 100.0,
        None => value.parse::<f32>().ok()?,
    };
    number.is_finite().then_some(number)
}

fn parse_pixels(value: &str) -> Option<f32> {
    match parse_length(value)? {
        Length::Px(px) => Some(px),
        _ => None,
    }
}

pub(crate) fn parse_z_length(value: &str) -> Option<Length> {
    let len = parse_length(value)?;
    if len == Length::Auto || len.has_percent() {
        return None;
    }
    Some(len)
}

// one function from a transform list, such as rotate(45deg) or matrix(1, 0, 0, 1, 10, 0)
fn parse_function(name: &str, arguments: &[&str]) -> Option<TransformOp> {
    let count = arguments.len();
    let number = |index: usize| arguments.get(index).and_then(|value| parse_number(value));
    let angle = |index: usize| arguments.get(index).and_then(|value| parse_angle(value));
    let length = |index: usize| {
        arguments
            .get(index)
            .and_then(|value| parse_length(value))
            .filter(|l| *l != Length::Auto)
    };
    let zero = Length::px(0.0);
    Some(match (name, count) {
        ("translate", 1) => TransformOp::Translate(length(0)?, zero, zero),
        ("translate", 2) => TransformOp::Translate(length(0)?, length(1)?, zero),
        ("translatex", 1) => TransformOp::Translate(length(0)?, zero, zero),
        ("translatey", 1) => TransformOp::Translate(zero, length(0)?, zero),
        ("translatez", 1) => TransformOp::Translate(zero, zero, parse_z_length(arguments[0])?),
        ("translate3d", 3) => {
            TransformOp::Translate(length(0)?, length(1)?, parse_z_length(arguments[2])?)
        }
        ("scale", 1) => TransformOp::Scale(number(0)?, number(0)?, 1.0),
        ("scale", 2) => TransformOp::Scale(number(0)?, number(1)?, 1.0),
        ("scalex", 1) => TransformOp::Scale(number(0)?, 1.0, 1.0),
        ("scaley", 1) => TransformOp::Scale(1.0, number(0)?, 1.0),
        ("scalez", 1) => TransformOp::Scale(1.0, 1.0, number(0)?),
        ("scale3d", 3) => TransformOp::Scale(number(0)?, number(1)?, number(2)?),
        ("rotate" | "rotatez", 1) => TransformOp::Rotate(0.0, 0.0, 1.0, angle(0)?),
        ("rotatex", 1) => TransformOp::Rotate(1.0, 0.0, 0.0, angle(0)?),
        ("rotatey", 1) => TransformOp::Rotate(0.0, 1.0, 0.0, angle(0)?),
        ("rotate3d", 4) => TransformOp::Rotate(number(0)?, number(1)?, number(2)?, angle(3)?),
        ("skew", 1) => TransformOp::Skew(angle(0)?, 0.0),
        ("skew", 2) => TransformOp::Skew(angle(0)?, angle(1)?),
        ("skewx", 1) => TransformOp::Skew(angle(0)?, 0.0),
        ("skewy", 1) => TransformOp::Skew(0.0, angle(0)?),
        ("perspective", 1) => TransformOp::Perspective(match arguments[0].trim() {
            "none" => 0.0,
            value => parse_pixels(value)?,
        }),
        ("matrix", 6) => {
            let values = (0..6).map(number).collect::<Option<Vec<_>>>()?;
            TransformOp::Matrix(Matrix::affine(
                values[0], values[1], values[2], values[3], values[4], values[5],
            ))
        }
        ("matrix3d", 16) => {
            let values = (0..16).map(number).collect::<Option<Vec<_>>>()?;
            TransformOp::Matrix(Matrix(values.try_into().ok()?))
        }
        _ => return None,
    })
}

pub(crate) const MAX_TRANSFORM_FUNCTIONS: usize = 16;

// a space-separated list of name(arguments) functions; parentheses nest, so calc() and
// var() arguments stay whole, and arguments split only on top-level commas
pub(crate) fn functions(value: &str) -> Option<Vec<(&str, Vec<&str>)>> {
    let mut output = Vec::new();
    let mut rest = value.trim();
    while !rest.is_empty() {
        let open = rest.find('(')?;
        let mut depth = 0_usize;
        let mut close = None;
        let mut commas = Vec::new();
        for (index, character) in rest[open..].char_indices() {
            match character {
                '(' => depth += 1,
                ')' => {
                    depth -= 1;
                    if depth == 0 {
                        close = Some(open + index);
                        break;
                    }
                }
                ',' if depth == 1 => commas.push(open + index),
                _ => {}
            }
        }
        let close = close?;
        let mut arguments = Vec::new();
        let mut start = open + 1;
        for comma in commas {
            arguments.push(rest[start..comma].trim());
            start = comma + 1;
        }
        arguments.push(rest[start..close].trim());
        output.push((rest[..open].trim(), arguments));
        rest = rest[close + 1..].trim_start();
    }
    Some(output)
}

// the whole list, or None when any function is unknown or malformed
pub(crate) fn parse_transform_list(value: &str) -> Option<Vec<TransformOp>> {
    parse_operations(value).map(|(ops, _)| ops)
}

fn parse_operations(value: &str) -> Option<(Vec<TransformOp>, bool)> {
    let mut ops = Vec::new();
    let mut has_depth = false;
    for (name, arguments) in functions(value)? {
        let name = name.to_ascii_lowercase();
        ops.push(parse_function(&name, &arguments)?);
        if ops.len() > MAX_TRANSFORM_FUNCTIONS {
            return None;
        }
        // even an identity translateZ can move text onto its own surface
        has_depth |= matches!(
            name.as_str(),
            "translatez"
                | "translate3d"
                | "rotatex"
                | "rotatey"
                | "rotate3d"
                | "scalez"
                | "scale3d"
                | "matrix3d"
        );
    }
    (!ops.is_empty()).then_some((ops, has_depth))
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum RaySize {
    ClosestSide,
    ClosestCorner,
    FarthestSide,
    FarthestCorner,
    Sides,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum MotionCoordBox {
    Border,
    Padding,
    Content,
    Margin,
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub(crate) enum ShapeRadius {
    Length(Length),
    ClosestSide,
    FarthestSide,
}

#[derive(Clone, Debug, PartialEq)]
pub(crate) enum MotionBasicShape {
    BoxOnly,
    Inset([Length; 4], Box<CornerLengths>),
    Xywh([Length; 4], Box<CornerLengths>),
    Rect([Length; 4], Box<CornerLengths>),
    Circle(ShapeRadius, Option<(Length, Length)>),
    Ellipse((ShapeRadius, ShapeRadius), Option<(Length, Length)>),
    Polygon(Vec<(Length, Length)>),
}

#[derive(Clone, Debug, Default, PartialEq)]
pub(crate) enum OffsetPath {
    #[default]
    None,
    Ray {
        angle: f32,
        size: RaySize,
        contain: bool,
        position: Option<(Length, Length)>,
    },
    Path {
        segments: Rc<[crate::svg::Segment]>,
    },
    Shape {
        coord_box: MotionCoordBox,
        shape: MotionBasicShape,
    },
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub(crate) enum OffsetRotate {
    Auto(f32),
    Fixed(f32),
}

impl Default for OffsetRotate {
    fn default() -> Self {
        Self::Auto(0.0)
    }
}

#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub(crate) enum OffsetAnchor {
    #[default]
    Auto,
    Position(Length, Length),
}

#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub(crate) enum OffsetPosition {
    #[default]
    Normal,
    Auto,
    Position(Length, Length),
}

#[derive(Clone, Debug, PartialEq)]
pub(crate) struct MotionPathData {
    pub(crate) path: OffsetPath,
    pub(crate) distance: Length,
    pub(crate) rotate: OffsetRotate,
    pub(crate) anchor: OffsetAnchor,
    pub(crate) position: OffsetPosition,
}

impl Default for MotionPathData {
    fn default() -> Self {
        Self {
            path: OffsetPath::None,
            distance: Length::px(0.0),
            rotate: OffsetRotate::Auto(0.0),
            anchor: OffsetAnchor::Auto,
            position: OffsetPosition::Normal,
        }
    }
}

impl MotionPathData {
    pub(crate) fn is_active(&self) -> bool {
        self.path != OffsetPath::None || self.position != OffsetPosition::Normal
    }

    pub(crate) fn is_default(&self) -> bool {
        self.path == OffsetPath::None
            && self.distance == Length::px(0.0)
            && self.rotate == OffsetRotate::Auto(0.0)
            && self.anchor == OffsetAnchor::Auto
            && self.position == OffsetPosition::Normal
    }
}

// compact 4-byte handle kept on copyable computed style
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub(crate) struct MotionPathStyle(NonZeroU32);

thread_local! {
    static MOTION_PATHS: RefCell<Vec<MotionPathData>> = const { RefCell::new(Vec::new()) };
}

impl MotionPathStyle {
    pub(crate) fn intern(data: MotionPathData) -> Option<Self> {
        if data.is_default() {
            return None;
        }
        MOTION_PATHS.with(|table| {
            let mut table = table.borrow_mut();
            if let Some(pos) = table.iter().position(|existing| existing == &data) {
                return NonZeroU32::new((pos + 1) as u32).map(Self);
            }
            let id = table.len() + 1;
            table.push(data);
            NonZeroU32::new(id as u32).map(Self)
        })
    }

    pub(crate) fn data(self) -> MotionPathData {
        MOTION_PATHS.with(|table| {
            table
                .borrow()
                .get(self.0.get() as usize - 1)
                .cloned()
                .unwrap_or_default()
        })
    }

    pub(crate) fn is_active(self) -> bool {
        MOTION_PATHS.with(|table| {
            table
                .borrow()
                .get(self.0.get() as usize - 1)
                .is_some_and(MotionPathData::is_active)
        })
    }
}

#[derive(Clone, Copy, Debug)]
pub(crate) struct MotionContainerBox {
    pub(crate) x: f32,
    pub(crate) y: f32,
    pub(crate) width: f32,
    pub(crate) height: f32,
    pub(crate) border: [f32; 4],
    pub(crate) padding: [f32; 4],
    pub(crate) margin: [f32; 4],
    pub(crate) radii: CornerRadii,
}

impl MotionContainerBox {
    pub(crate) fn from_rect(rect: Rect) -> Self {
        Self {
            x: rect.x,
            y: rect.y,
            width: rect.width.max(0.0),
            height: rect.height.max(0.0),
            border: [0.0; 4],
            padding: [0.0; 4],
            margin: [0.0; 4],
            radii: [(0.0, 0.0); 4],
        }
    }

    fn reference_box(&self, coord_box: MotionCoordBox) -> (Rect, CornerRadii) {
        match coord_box {
            MotionCoordBox::Border => (
                Rect {
                    x: self.x,
                    y: self.y,
                    width: self.width.max(0.0),
                    height: self.height.max(0.0),
                },
                self.radii,
            ),
            MotionCoordBox::Padding => (
                Rect {
                    x: self.x + self.border[3],
                    y: self.y + self.border[0],
                    width: (self.width - self.border[3] - self.border[1]).max(0.0),
                    height: (self.height - self.border[0] - self.border[2]).max(0.0),
                },
                inset_motion_radii(self.radii, self.border),
            ),
            MotionCoordBox::Content => {
                let inset = [
                    self.border[0] + self.padding[0],
                    self.border[1] + self.padding[1],
                    self.border[2] + self.padding[2],
                    self.border[3] + self.padding[3],
                ];
                (
                    Rect {
                        x: self.x + inset[3],
                        y: self.y + inset[0],
                        width: (self.width - inset[3] - inset[1]).max(0.0),
                        height: (self.height - inset[0] - inset[2]).max(0.0),
                    },
                    inset_motion_radii(self.radii, inset),
                )
            }
            MotionCoordBox::Margin => (
                Rect {
                    x: self.x - self.margin[3],
                    y: self.y - self.margin[0],
                    width: (self.width + self.margin[3] + self.margin[1]).max(0.0),
                    height: (self.height + self.margin[0] + self.margin[2]).max(0.0),
                },
                outset_motion_radii(self.radii, self.margin),
            ),
        }
    }
}

fn inset_motion_radii(radii: CornerRadii, inset: [f32; 4]) -> CornerRadii {
    [
        (
            (radii[0].0 - inset[3]).max(0.0),
            (radii[0].1 - inset[0]).max(0.0),
        ),
        (
            (radii[1].0 - inset[1]).max(0.0),
            (radii[1].1 - inset[0]).max(0.0),
        ),
        (
            (radii[2].0 - inset[1]).max(0.0),
            (radii[2].1 - inset[2]).max(0.0),
        ),
        (
            (radii[3].0 - inset[3]).max(0.0),
            (radii[3].1 - inset[2]).max(0.0),
        ),
    ]
}

fn outset_motion_radii(radii: CornerRadii, outset: [f32; 4]) -> CornerRadii {
    [
        (
            if radii[0].0 > 0.0 {
                radii[0].0 + outset[3].max(0.0)
            } else {
                0.0
            },
            if radii[0].1 > 0.0 {
                radii[0].1 + outset[0].max(0.0)
            } else {
                0.0
            },
        ),
        (
            if radii[1].0 > 0.0 {
                radii[1].0 + outset[1].max(0.0)
            } else {
                0.0
            },
            if radii[1].1 > 0.0 {
                radii[1].1 + outset[0].max(0.0)
            } else {
                0.0
            },
        ),
        (
            if radii[2].0 > 0.0 {
                radii[2].0 + outset[1].max(0.0)
            } else {
                0.0
            },
            if radii[2].1 > 0.0 {
                radii[2].1 + outset[2].max(0.0)
            } else {
                0.0
            },
        ),
        (
            if radii[3].0 > 0.0 {
                radii[3].0 + outset[3].max(0.0)
            } else {
                0.0
            },
            if radii[3].1 > 0.0 {
                radii[3].1 + outset[2].max(0.0)
            } else {
                0.0
            },
        ),
    ]
}

fn parse_motion_coord_box(word: &str) -> Option<MotionCoordBox> {
    match word.to_ascii_lowercase().as_str() {
        "border-box" | "fill-box" | "stroke-box" | "view-box" => Some(MotionCoordBox::Border),
        "padding-box" => Some(MotionCoordBox::Padding),
        "content-box" => Some(MotionCoordBox::Content),
        "margin-box" => Some(MotionCoordBox::Margin),
        _ => None,
    }
}

fn parse_ray_size(word: &str) -> Option<RaySize> {
    match word.to_ascii_lowercase().as_str() {
        "closest-side" => Some(RaySize::ClosestSide),
        "closest-corner" => Some(RaySize::ClosestCorner),
        "farthest-side" => Some(RaySize::FarthestSide),
        "farthest-corner" => Some(RaySize::FarthestCorner),
        "sides" => Some(RaySize::Sides),
        _ => None,
    }
}

fn is_explicit_angle_token(word: &str) -> bool {
    let trimmed = word.trim();
    if trimmed == "0" {
        return false;
    }
    parse_angle(trimmed).is_some()
}

fn parse_ray(arguments: &str) -> Option<OffsetPath> {
    let words = split_words(arguments);
    if words.is_empty() {
        return None;
    }
    let mut angle: Option<f32> = None;
    let mut size: Option<RaySize> = None;
    let mut contain = false;
    let mut position: Option<(Length, Length)> = None;
    let mut i = 0;
    while i < words.len() {
        let word = words[i];
        if word.eq_ignore_ascii_case("at") {
            if position.is_some() {
                return None;
            }
            i += 1;
            let start = i;
            while i < words.len()
                && !words[i].eq_ignore_ascii_case("contain")
                && parse_ray_size(words[i]).is_none()
                && !is_explicit_angle_token(words[i])
            {
                i += 1;
            }
            if i == start {
                return None;
            }
            position = Some(parse_css_position(&words[start..i].join(" "))?);
            continue;
        }
        if word.eq_ignore_ascii_case("contain") {
            if contain {
                return None;
            }
            contain = true;
            i += 1;
            continue;
        }
        if let Some(parsed_size) = parse_ray_size(word) {
            if size.is_some() {
                return None;
            }
            size = Some(parsed_size);
            i += 1;
            continue;
        }
        if let Some(parsed_angle) = parse_angle(word) {
            if angle.is_some() {
                return None;
            }
            angle = Some(parsed_angle);
            i += 1;
            continue;
        }
        return None;
    }
    Some(OffsetPath::Ray {
        angle: angle?,
        size: size.unwrap_or(RaySize::ClosestSide),
        contain,
        position,
    })
}

fn motion_length(word: &str) -> Option<Length> {
    parse_length(word).filter(|len| *len != Length::Auto)
}

fn split_motion_round(arguments: &str) -> Option<(Vec<&str>, CornerLengths)> {
    let words = split_words(arguments);
    let round = words
        .iter()
        .position(|word| word.eq_ignore_ascii_case("round"));
    let (head, radii) = words.split_at(round.unwrap_or(words.len()));
    let radii = match radii {
        [] => SQUARE_CORNERS,
        [_, radii @ ..] => crate::border::parse_radii(&radii.join(" "))?,
    };
    Some((head.to_vec(), radii))
}

type MotionRadiiAt = (Vec<ShapeRadius>, Option<(Length, Length)>);

fn parse_motion_radii_at(arguments: &str) -> Option<MotionRadiiAt> {
    let words = split_words(arguments);
    let at = words
        .iter()
        .position(|word| word.eq_ignore_ascii_case("at"));
    let (radii, position) = words.split_at(at.unwrap_or(words.len()));
    let radii = radii
        .iter()
        .map(|word| match word.to_ascii_lowercase().as_str() {
            "closest-side" => Some(ShapeRadius::ClosestSide),
            "farthest-side" => Some(ShapeRadius::FarthestSide),
            _ => motion_length(word)
                .filter(|length| length.resolve(1.0, 16.0).is_none_or(|px| px >= 0.0))
                .map(ShapeRadius::Length),
        })
        .collect::<Option<Vec<_>>>()?;
    let center = match position {
        [] => None,
        [_, pos @ ..] if !pos.is_empty() => Some(parse_css_position(&pos.join(" "))?),
        _ => return None,
    };
    Some((radii, center))
}

fn parse_motion_basic_shape(name: &str, arguments: &str) -> Option<MotionBasicShape> {
    match name {
        "inset" => {
            let (edges, radii) = split_motion_round(arguments)?;
            let edges = edges
                .iter()
                .map(|word| motion_length(word))
                .collect::<Option<Vec<_>>>()?;
            Some(MotionBasicShape::Inset(
                crate::border::expand(&edges)?,
                Box::new(radii),
            ))
        }
        "xywh" => {
            let (coords, radii) = split_motion_round(arguments)?;
            let [lx, ly, lw, lh] = coords.as_slice() else {
                return None;
            };
            let lx = motion_length(lx)?;
            let ly = motion_length(ly)?;
            let lw = motion_length(lw)
                .filter(|len| len.resolve(1.0, 16.0).is_none_or(|px| px >= 0.0))?;
            let lh = motion_length(lh)
                .filter(|len| len.resolve(1.0, 16.0).is_none_or(|px| px >= 0.0))?;
            Some(MotionBasicShape::Xywh([lx, ly, lw, lh], Box::new(radii)))
        }
        "rect" => {
            let (coords, radii) = split_motion_round(arguments)?;
            let [t, r, b, l] = coords.as_slice() else {
                return None;
            };
            let coord = |word: &str| {
                if word.eq_ignore_ascii_case("auto") {
                    Some(Length::Auto)
                } else {
                    motion_length(word)
                }
            };
            Some(MotionBasicShape::Rect(
                [coord(t)?, coord(r)?, coord(b)?, coord(l)?],
                Box::new(radii),
            ))
        }
        "circle" => {
            let (radii, center) = parse_motion_radii_at(arguments)?;
            match radii.as_slice() {
                [] => Some(MotionBasicShape::Circle(ShapeRadius::ClosestSide, center)),
                [radius] => Some(MotionBasicShape::Circle(*radius, center)),
                _ => None,
            }
        }
        "ellipse" => {
            let (radii, center) = parse_motion_radii_at(arguments)?;
            match radii.as_slice() {
                [] => Some(MotionBasicShape::Ellipse(
                    (ShapeRadius::ClosestSide, ShapeRadius::ClosestSide),
                    center,
                )),
                [rx, ry] => Some(MotionBasicShape::Ellipse((*rx, *ry), center)),
                _ => None,
            }
        }
        "polygon" => {
            let mut parts = split_top_level(arguments);
            let first = parts.first()?.trim().to_ascii_lowercase();
            if first == "evenodd" || first == "nonzero" {
                parts.remove(0);
            }
            if parts.is_empty() || parts.len() > 256 {
                return None;
            }
            let points = parts
                .into_iter()
                .map(|part| match split_words(part).as_slice() {
                    [px, py] => Some((motion_length(px)?, motion_length(py)?)),
                    _ => None,
                })
                .collect::<Option<Vec<_>>>()?;
            Some(MotionBasicShape::Polygon(points))
        }
        _ => None,
    }
}

fn parse_motion_svg_path(arguments: &str) -> Option<OffsetPath> {
    let trimmed = arguments.trim();
    let path_str = if !trimmed.starts_with(['"', '\''])
        && let Some((head, tail)) = trimmed.split_once(',')
    {
        let rule = head.trim().to_ascii_lowercase();
        if rule != "evenodd" && rule != "nonzero" {
            return None;
        }
        tail.trim()
    } else {
        trimmed
    };
    let unquoted = path_str
        .strip_prefix('"')
        .and_then(|s| s.strip_suffix('"'))
        .or_else(|| {
            path_str
                .strip_prefix('\'')
                .and_then(|s| s.strip_suffix('\''))
        })?;
    let segments: Rc<[crate::svg::Segment]> = Rc::from(crate::svg::parse_whole_path(unquoted)?);
    (!segments.is_empty()).then_some(OffsetPath::Path { segments })
}

pub(crate) fn parse_offset_path(value: &str) -> Option<OffsetPath> {
    let trimmed = value.trim();
    if trimmed.is_empty() {
        return None;
    }
    if trimmed.eq_ignore_ascii_case("none") {
        return Some(OffsetPath::None);
    }
    let words = split_words(trimmed);
    if words.len() == 1
        && let Some((name, rest)) = words[0].split_once('(')
        && let Some(args) = rest.strip_suffix(')')
    {
        match name.to_ascii_lowercase().as_str() {
            "ray" => return parse_ray(args),
            "path" => return parse_motion_svg_path(args),
            _ => {}
        }
    }
    let mut shape: Option<MotionBasicShape> = None;
    let mut coord_box: Option<MotionCoordBox> = None;
    for word in words {
        if let Some(cbox) = parse_motion_coord_box(word) {
            if coord_box.is_some() {
                return None;
            }
            coord_box = Some(cbox);
            continue;
        }
        let (name, rest) = word.split_once('(')?;
        let args = rest.strip_suffix(')')?;
        if shape.is_some() {
            return None;
        }
        shape = Some(parse_motion_basic_shape(&name.to_ascii_lowercase(), args)?);
    }
    match (shape, coord_box) {
        (Some(shape), cbox) => Some(OffsetPath::Shape {
            coord_box: cbox.unwrap_or(MotionCoordBox::Border),
            shape,
        }),
        (None, Some(coord_box)) => Some(OffsetPath::Shape {
            coord_box,
            shape: MotionBasicShape::BoxOnly,
        }),
        (None, None) => None,
    }
}

pub(crate) fn parse_offset_distance(value: &str) -> Option<Length> {
    let trimmed = value.trim();
    if trimmed.is_empty() {
        return None;
    }
    parse_length(trimmed).filter(|len| *len != Length::Auto)
}

pub(crate) fn parse_offset_rotate(value: &str) -> Option<OffsetRotate> {
    let words = split_words(value);
    match words.as_slice() {
        [single] => {
            if single.eq_ignore_ascii_case("auto") {
                Some(OffsetRotate::Auto(0.0))
            } else if single.eq_ignore_ascii_case("reverse") {
                Some(OffsetRotate::Auto(PI))
            } else {
                Some(OffsetRotate::Fixed(parse_angle(single)?))
            }
        }
        [first, second] => {
            if first.eq_ignore_ascii_case("auto") {
                Some(OffsetRotate::Auto(parse_angle(second)?))
            } else if second.eq_ignore_ascii_case("auto") {
                Some(OffsetRotate::Auto(parse_angle(first)?))
            } else if first.eq_ignore_ascii_case("reverse") {
                Some(OffsetRotate::Auto(PI + parse_angle(second)?))
            } else if second.eq_ignore_ascii_case("reverse") {
                Some(OffsetRotate::Auto(PI + parse_angle(first)?))
            } else {
                None
            }
        }
        _ => None,
    }
}

// parses 1-, 2-, 3-, or 4-value css <position> including edge-offset pairs like "right 10px bottom 5px"
pub(crate) fn parse_css_position(value: &str) -> Option<(Length, Length)> {
    let words = split_words(value.trim());
    if words.is_empty() || words.len() > 4 {
        return None;
    }
    if words.len() <= 2 {
        let (x, y) = crate::css::parse_background_position(value)?;
        return (x != Length::Auto && y != Length::Auto).then_some((x, y));
    }
    let edge_offset = |edge: &str, offset: &str| -> Option<Length> {
        let len = motion_length(offset)?;
        match edge {
            "left" | "top" => Some(len),
            "right" | "bottom" => crate::css::from_end(offset),
            _ => None,
        }
    };
    let mut horizontal: Option<Length> = None;
    let mut vertical: Option<Length> = None;
    let mut idx = 0;
    while idx < words.len() {
        let kw = words[idx].to_ascii_lowercase();
        match kw.as_str() {
            "left" | "right" => {
                if horizontal.is_some() {
                    return None;
                }
                if idx + 1 < words.len() && motion_length(words[idx + 1]).is_some() {
                    horizontal = Some(edge_offset(&kw, words[idx + 1])?);
                    idx += 2;
                } else {
                    horizontal = Some(Length::percent(if kw == "left" { 0.0 } else { 100.0 }));
                    idx += 1;
                }
            }
            "top" | "bottom" => {
                if vertical.is_some() {
                    return None;
                }
                if idx + 1 < words.len() && motion_length(words[idx + 1]).is_some() {
                    vertical = Some(edge_offset(&kw, words[idx + 1])?);
                    idx += 2;
                } else {
                    vertical = Some(Length::percent(if kw == "top" { 0.0 } else { 100.0 }));
                    idx += 1;
                }
            }
            "center" => {
                if horizontal.is_none() && idx == 0 {
                    horizontal = Some(Length::percent(50.0));
                } else if vertical.is_none() {
                    vertical = Some(Length::percent(50.0));
                } else if horizontal.is_none() {
                    horizontal = Some(Length::percent(50.0));
                } else {
                    return None;
                }
                idx += 1;
            }
            _ => return None,
        }
    }
    Some((horizontal?, vertical?))
}

pub(crate) fn parse_offset_anchor(value: &str) -> Option<OffsetAnchor> {
    let trimmed = value.trim();
    if trimmed.is_empty() {
        return None;
    }
    if trimmed.eq_ignore_ascii_case("auto") {
        return Some(OffsetAnchor::Auto);
    }
    let (x, y) = parse_css_position(trimmed)?;
    Some(OffsetAnchor::Position(x, y))
}

pub(crate) fn parse_offset_position(value: &str) -> Option<OffsetPosition> {
    let trimmed = value.trim();
    if trimmed.is_empty() {
        return None;
    }
    if trimmed.eq_ignore_ascii_case("normal") {
        return Some(OffsetPosition::Normal);
    }
    if trimmed.eq_ignore_ascii_case("auto") {
        return Some(OffsetPosition::Auto);
    }
    let (x, y) = parse_css_position(trimmed)?;
    Some(OffsetPosition::Position(x, y))
}

fn is_basic_shape_word(word: &str) -> bool {
    let Some((name, rest)) = word.split_once('(') else {
        return false;
    };
    rest.ends_with(')')
        && matches!(
            name.to_ascii_lowercase().as_str(),
            "inset" | "xywh" | "rect" | "circle" | "ellipse" | "polygon"
        )
}

fn is_motion_path_head_word(word: &str) -> bool {
    if word.eq_ignore_ascii_case("none") || parse_motion_coord_box(word).is_some() {
        return true;
    }
    let Some((name, rest)) = word.split_once('(') else {
        return false;
    };
    rest.ends_with(')')
        && matches!(
            name.to_ascii_lowercase().as_str(),
            "path" | "ray" | "inset" | "xywh" | "rect" | "circle" | "ellipse" | "polygon"
        )
}

fn split_top_level_slash_once(value: &str) -> Option<(&str, Option<&str>)> {
    let bytes = value.as_bytes();
    let mut depth = 0_usize;
    let mut quote: Option<u8> = None;
    let mut slash: Option<usize> = None;
    let mut i = 0;
    while i < bytes.len() {
        let b = bytes[i];
        if let Some(q) = quote {
            if b == b'\\' {
                i += 2;
                continue;
            }
            if b == q {
                quote = None;
            }
        } else {
            match b {
                b'"' | b'\'' => quote = Some(b),
                b'(' => depth += 1,
                b')' => depth = depth.saturating_sub(1),
                b'/' if depth == 0 => {
                    if slash.is_some() {
                        return None;
                    }
                    slash = Some(i);
                }
                _ => {}
            }
        }
        i += 1;
    }
    Some(match slash {
        Some(at) => (&value[..at], Some(&value[at + 1..])),
        None => (value, None),
    })
}

pub(crate) struct ParsedOffsetShorthand {
    pub(crate) data: MotionPathData,
    pub(crate) position: String,
    pub(crate) path: String,
    pub(crate) distance: String,
    pub(crate) rotate: String,
    pub(crate) anchor: String,
}

// parses offset shorthand with optional position, path, distance/rotate, and / anchor
pub(crate) fn parse_offset_shorthand_parts(value: &str) -> Option<ParsedOffsetShorthand> {
    let (left, right) = split_top_level_slash_once(value.trim())?;
    let left = left.trim();
    if left.is_empty() {
        return None;
    }
    let (anchor, anchor_str) = match right {
        Some(raw) => {
            let trimmed = raw.trim();
            (parse_offset_anchor(trimmed)?, trimmed.to_string())
        }
        None => (OffsetAnchor::Auto, "auto".to_string()),
    };
    let words = split_words(left);
    if words.is_empty() {
        return None;
    }
    let path_start = words.iter().position(|w| is_motion_path_head_word(w));
    let Some(path_idx) = path_start else {
        let position = parse_offset_position(left)?;
        return Some(ParsedOffsetShorthand {
            data: MotionPathData {
                path: OffsetPath::None,
                distance: Length::px(0.0),
                rotate: OffsetRotate::Auto(0.0),
                anchor,
                position,
            },
            position: left.to_string(),
            path: "none".to_string(),
            distance: "0px".to_string(),
            rotate: "auto".to_string(),
            anchor: anchor_str,
        });
    };
    let (position, position_str) = if path_idx > 0 {
        let pos_str = words[..path_idx].join(" ");
        (parse_offset_position(&pos_str)?, pos_str)
    } else {
        (OffsetPosition::Normal, "normal".to_string())
    };
    let mut path_end = path_idx + 1;
    if path_end < words.len() {
        let first = words[path_idx];
        let second = words[path_end];
        if (parse_motion_coord_box(first).is_some() && is_basic_shape_word(second))
            || (is_basic_shape_word(first) && parse_motion_coord_box(second).is_some())
        {
            path_end += 1;
        }
    }
    let path_str = words[path_idx..path_end].join(" ");
    let path = parse_offset_path(&path_str)?;
    let tail = &words[path_end..];
    let (distance, distance_str, rotate, rotate_str) = match tail {
        [] => (
            Length::px(0.0),
            "0px".to_string(),
            OffsetRotate::Auto(0.0),
            "auto".to_string(),
        ),
        [a] => {
            if let Some(dist) = parse_offset_distance(a) {
                (
                    dist,
                    (*a).to_string(),
                    OffsetRotate::Auto(0.0),
                    "auto".to_string(),
                )
            } else {
                let rot = parse_offset_rotate(a)?;
                (Length::px(0.0), "0px".to_string(), rot, (*a).to_string())
            }
        }
        [a, b] => {
            let pair = format!("{a} {b}");
            if let Some(rot) = parse_offset_rotate(&pair) {
                (Length::px(0.0), "0px".to_string(), rot, pair)
            } else if let (Some(dist), Some(rot)) =
                (parse_offset_distance(a), parse_offset_rotate(b))
            {
                (dist, (*a).to_string(), rot, (*b).to_string())
            } else if let (Some(rot), Some(dist)) =
                (parse_offset_rotate(a), parse_offset_distance(b))
            {
                (dist, (*b).to_string(), rot, (*a).to_string())
            } else {
                return None;
            }
        }
        [a, b, c] => {
            let bc = format!("{b} {c}");
            let ab = format!("{a} {b}");
            if let (Some(dist), Some(rot)) = (parse_offset_distance(a), parse_offset_rotate(&bc)) {
                (dist, (*a).to_string(), rot, bc)
            } else if let (Some(rot), Some(dist)) =
                (parse_offset_rotate(&ab), parse_offset_distance(c))
            {
                (dist, (*c).to_string(), rot, ab)
            } else {
                return None;
            }
        }
        _ => return None,
    };
    Some(ParsedOffsetShorthand {
        data: MotionPathData {
            path,
            distance,
            rotate,
            anchor,
            position,
        },
        position: position_str,
        path: path_str,
        distance: distance_str,
        rotate: rotate_str,
        anchor: anchor_str,
    })
}

pub(crate) fn parse_offset_shorthand(value: &str) -> Option<MotionPathData> {
    parse_offset_shorthand_parts(value).map(|parts| parts.data)
}

#[derive(Clone, Copy)]
struct PathSeg {
    p0: (f32, f32),
    p1: (f32, f32),
    len: f32,
}

fn push_line_seg(out: &mut Vec<PathSeg>, p0: (f32, f32), p1: (f32, f32)) {
    let len = (p1.0 - p0.0).hypot(p1.1 - p0.1);
    if len > 1e-6 && len.is_finite() {
        out.push(PathSeg { p0, p1, len });
    }
}

fn flatten_cubic(
    p0: (f32, f32),
    p1: (f32, f32),
    p2: (f32, f32),
    p3: (f32, f32),
    depth: u8,
    out: &mut Vec<PathSeg>,
) {
    let dx = p3.0 - p0.0;
    let dy = p3.1 - p0.1;
    let d1 = ((p1.0 - p3.0) * dy - (p1.1 - p3.1) * dx).abs();
    let d2 = ((p2.0 - p3.0) * dy - (p2.1 - p3.1) * dx).abs();
    let chord_sq = dx * dx + dy * dy;
    let flat = (d1 + d2) * (d1 + d2) <= 0.0025 * chord_sq.max(1.0);
    if depth >= 6 || flat {
        push_line_seg(out, p0, p3);
        return;
    }
    let mid = |a: (f32, f32), b: (f32, f32)| ((a.0 + b.0) * 0.5, (a.1 + b.1) * 0.5);
    let m01 = mid(p0, p1);
    let m12 = mid(p1, p2);
    let m23 = mid(p2, p3);
    let m012 = mid(m01, m12);
    let m123 = mid(m12, m23);
    let m0123 = mid(m012, m123);
    flatten_cubic(p0, m01, m012, m0123, depth + 1, out);
    flatten_cubic(m0123, m123, m23, p3, depth + 1, out);
}

fn push_ellipse_arc(
    out: &mut Vec<PathSeg>,
    center: (f32, f32),
    rx: f32,
    ry: f32,
    start_angle: f32,
    end_angle: f32,
    steps: usize,
) {
    if rx <= 0.0 || ry <= 0.0 || steps == 0 {
        return;
    }
    let mut prev = (
        center.0 + rx * start_angle.cos(),
        center.1 + ry * start_angle.sin(),
    );
    for step in 1..=steps {
        let t = step as f32 / steps as f32;
        let a = start_angle + (end_angle - start_angle) * t;
        let next = (center.0 + rx * a.cos(), center.1 + ry * a.sin());
        push_line_seg(out, prev, next);
        prev = next;
    }
}

fn sample_polyline(
    segs: &[PathSeg],
    fallback_point: (f32, f32),
    distance: Length,
    closed: bool,
    font_size: f32,
) -> ((f32, f32), f32) {
    let total: f32 = segs.iter().map(|s| s.len).sum();
    if total <= 1e-6 || segs.is_empty() {
        return (fallback_point, 0.0);
    }
    let raw = distance.resolve(total, font_size).unwrap_or(0.0);
    let target = if closed {
        let wrapped = raw.rem_euclid(total);
        if (wrapped - total).abs() <= 1e-5 {
            0.0
        } else {
            wrapped
        }
    } else {
        raw.clamp(0.0, total)
    };
    let mut accum = 0.0_f32;
    for (idx, seg) in segs.iter().enumerate() {
        let end = accum + seg.len;
        let last = idx + 1 == segs.len();
        if target < end || last {
            let t = ((target - accum) / seg.len).clamp(0.0, 1.0);
            let px = seg.p0.0 + (seg.p1.0 - seg.p0.0) * t;
            let py = seg.p0.1 + (seg.p1.1 - seg.p0.1) * t;
            let tangent = (seg.p1.1 - seg.p0.1).atan2(seg.p1.0 - seg.p0.0);
            return ((px, py), tangent);
        }
        accum = end;
    }
    let last = segs[segs.len() - 1];
    (
        last.p1,
        (last.p1.1 - last.p0.1).atan2(last.p1.0 - last.p0.0),
    )
}

fn rounded_rect_segments(rect: Rect, radii: CornerRadii) -> Vec<PathSeg> {
    let (x, y, w, h) = (rect.x, rect.y, rect.width.max(0.0), rect.height.max(0.0));
    let [tl, tr, br, bl] = radii;
    let mut segs = Vec::with_capacity(72);
    // start at top edge after top-left corner curve, moving clockwise
    push_line_seg(&mut segs, (x + tl.0, y), (x + w - tr.0, y));
    push_ellipse_arc(
        &mut segs,
        (x + w - tr.0, y + tr.1),
        tr.0,
        tr.1,
        -FRAC_PI_2,
        0.0,
        16,
    );
    push_line_seg(&mut segs, (x + w, y + tr.1), (x + w, y + h - br.1));
    push_ellipse_arc(
        &mut segs,
        (x + w - br.0, y + h - br.1),
        br.0,
        br.1,
        0.0,
        FRAC_PI_2,
        16,
    );
    push_line_seg(&mut segs, (x + w - br.0, y + h), (x + bl.0, y + h));
    push_ellipse_arc(
        &mut segs,
        (x + bl.0, y + h - bl.1),
        bl.0,
        bl.1,
        FRAC_PI_2,
        PI,
        16,
    );
    push_line_seg(&mut segs, (x, y + h - bl.1), (x, y + tl.1));
    push_ellipse_arc(
        &mut segs,
        (x + tl.0, y + tl.1),
        tl.0,
        tl.1,
        PI,
        PI + FRAC_PI_2,
        16,
    );
    segs
}

fn shape_radius_px(radius: ShapeRadius, sides: &[f32], reference: f32, font_size: f32) -> f32 {
    let distances = sides.iter().map(|side| side.abs());
    match radius {
        ShapeRadius::Length(len) => len.resolve(reference, font_size).unwrap_or(0.0),
        ShapeRadius::ClosestSide => distances.fold(f32::INFINITY, f32::min),
        ShapeRadius::FarthestSide => distances.fold(0.0, f32::max),
    }
    .max(0.0)
}

fn ray_length(
    (sx, sy): (f32, f32),
    (dx, dy): (f32, f32),
    (cb_w, cb_h): (f32, f32),
    size: RaySize,
    contain: bool,
    (box_w, box_h): (f32, f32),
) -> f32 {
    let inside = sx >= 0.0 && sx <= cb_w && sy >= 0.0 && sy <= cb_h;
    let raw = match size {
        RaySize::ClosestSide => {
            if !inside {
                0.0
            } else {
                sx.min(cb_w - sx).min(sy).min(cb_h - sy).max(0.0)
            }
        }
        RaySize::FarthestSide => sx
            .abs()
            .max((cb_w - sx).abs())
            .max(sy.abs())
            .max((cb_h - sy).abs()),
        RaySize::ClosestCorner => [(0.0, 0.0), (cb_w, 0.0), (0.0, cb_h), (cb_w, cb_h)]
            .into_iter()
            .map(|(cx, cy)| (sx - cx).hypot(sy - cy))
            .fold(f32::INFINITY, f32::min),
        RaySize::FarthestCorner => [(0.0, 0.0), (cb_w, 0.0), (0.0, cb_h), (cb_w, cb_h)]
            .into_iter()
            .map(|(cx, cy)| (sx - cx).hypot(sy - cy))
            .fold(0.0_f32, f32::max),
        RaySize::Sides => {
            if !inside {
                0.0
            } else {
                let mut t = f32::INFINITY;
                if dx > 1e-7 {
                    t = t.min((cb_w - sx) / dx);
                } else if dx < -1e-7 {
                    t = t.min(-sx / dx);
                }
                if dy > 1e-7 {
                    t = t.min((cb_h - sy) / dy);
                } else if dy < -1e-7 {
                    t = t.min(-sy / dy);
                }
                if t.is_finite() { t.max(0.0) } else { 0.0 }
            }
        }
    };
    if contain {
        (raw - 0.5 * box_w.max(box_h)).max(0.0)
    } else {
        raw.max(0.0)
    }
}

fn resolve_offset_start(
    position: OffsetPosition,
    ref_rect: Rect,
    box_rect: Rect,
    font_size: f32,
) -> (f32, f32) {
    match position {
        OffsetPosition::Normal => (ref_rect.width * 0.5, ref_rect.height * 0.5),
        OffsetPosition::Auto => (box_rect.x - ref_rect.x, box_rect.y - ref_rect.y),
        OffsetPosition::Position(px, py) => (
            px.resolve(ref_rect.width, font_size).unwrap_or(0.0),
            py.resolve(ref_rect.height, font_size).unwrap_or(0.0),
        ),
    }
}

#[cold]
#[inline(never)]
fn eval_motion_path_about_origin(
    data: &MotionPathData,
    box_rect: Rect,
    container: MotionContainerBox,
    origin: (f32, f32),
    font_size: f32,
) -> Option<Matrix> {
    if !data.is_active() {
        return None;
    }
    let anchor = match data.anchor {
        OffsetAnchor::Position(lx, ly) => (
            lx.resolve(box_rect.width, font_size).unwrap_or(origin.0),
            ly.resolve(box_rect.height, font_size).unwrap_or(origin.1),
        ),
        OffsetAnchor::Auto => match (&data.path, data.position) {
            (OffsetPath::None, OffsetPosition::Auto) => (0.0, 0.0),
            (OffsetPath::None, OffsetPosition::Position(px, py)) => (
                px.resolve(box_rect.width, font_size).unwrap_or(0.0),
                py.resolve(box_rect.height, font_size).unwrap_or(0.0),
            ),
            _ => origin,
        },
    };
    let ((world_x, world_y), tangent) = match &data.path {
        OffsetPath::None => {
            let cb_rect = Rect {
                x: container.x,
                y: container.y,
                width: container.width,
                height: container.height,
            };
            let (sx, sy) = resolve_offset_start(data.position, cb_rect, box_rect, font_size);
            ((container.x + sx, container.y + sy), 0.0)
        }
        OffsetPath::Ray {
            angle,
            size,
            contain,
            position,
        } => {
            let cb_rect = Rect {
                x: container.x,
                y: container.y,
                width: container.width,
                height: container.height,
            };
            let (sx, sy) = match position {
                Some((px, py)) => (
                    px.resolve(container.width, font_size).unwrap_or(0.0),
                    py.resolve(container.height, font_size).unwrap_or(0.0),
                ),
                None => resolve_offset_start(data.position, cb_rect, box_rect, font_size),
            };
            // ray 0deg points up along -y and increases clockwise
            let dx = angle.sin();
            let dy = -angle.cos();
            let len = ray_length(
                (sx, sy),
                (dx, dy),
                (container.width, container.height),
                *size,
                *contain,
                (box_rect.width, box_rect.height),
            );
            let dist = data.distance.resolve(len, font_size).unwrap_or(0.0);
            (
                (container.x + sx + dx * dist, container.y + sy + dy * dist),
                *angle - FRAC_PI_2,
            )
        }
        OffsetPath::Path { segments } => {
            let mut poly = Vec::new();
            let mut cur = (0.0_f32, 0.0_f32);
            let mut sub_start = (0.0_f32, 0.0_f32);
            let mut first_pt: Option<(f32, f32)> = None;
            let mut closed = false;
            for &seg in segments.iter() {
                match seg {
                    crate::svg::Segment::Move(pt) => {
                        cur = pt;
                        sub_start = pt;
                        first_pt.get_or_insert(pt);
                        closed = false;
                    }
                    crate::svg::Segment::Line(pt) => {
                        first_pt.get_or_insert(cur);
                        push_line_seg(&mut poly, cur, pt);
                        cur = pt;
                        closed = false;
                    }
                    crate::svg::Segment::Cubic(c1, c2, end) => {
                        first_pt.get_or_insert(cur);
                        flatten_cubic(cur, c1, c2, end, 0, &mut poly);
                        cur = end;
                        closed = false;
                    }
                    crate::svg::Segment::Close => {
                        push_line_seg(&mut poly, cur, sub_start);
                        cur = sub_start;
                        closed = true;
                    }
                }
            }
            let (pt, tan) = sample_polyline(
                &poly,
                first_pt.unwrap_or((0.0, 0.0)),
                data.distance,
                closed,
                font_size,
            );
            ((container.x + pt.0, container.y + pt.1), tan)
        }
        OffsetPath::Shape { coord_box, shape } => {
            let (ref_rect, ref_radii) = container.reference_box(*coord_box);
            let rx_len = |len: Length| len.resolve(ref_rect.width, font_size).unwrap_or(0.0);
            let ry_len = |len: Length| len.resolve(ref_rect.height, font_size).unwrap_or(0.0);
            match shape {
                MotionBasicShape::BoxOnly => {
                    let segs = rounded_rect_segments(ref_rect, ref_radii);
                    sample_polyline(
                        &segs,
                        (ref_rect.x, ref_rect.y),
                        data.distance,
                        true,
                        font_size,
                    )
                }
                MotionBasicShape::Inset([top, right, bottom, left], radii) => {
                    let rect = Rect {
                        x: ref_rect.x + rx_len(*left),
                        y: ref_rect.y + ry_len(*top),
                        width: (ref_rect.width - rx_len(*left) - rx_len(*right)).max(0.0),
                        height: (ref_rect.height - ry_len(*top) - ry_len(*bottom)).max(0.0),
                    };
                    let resolved_radii = crate::layout::resolve_inset_radii(
                        **radii,
                        (ref_rect.width, ref_rect.height),
                        (rect.width, rect.height),
                        font_size,
                    );
                    let segs = rounded_rect_segments(rect, resolved_radii);
                    sample_polyline(&segs, (rect.x, rect.y), data.distance, true, font_size)
                }
                MotionBasicShape::Xywh([lx, ly, lw, lh], radii) => {
                    let rect = Rect {
                        x: ref_rect.x + rx_len(*lx),
                        y: ref_rect.y + ry_len(*ly),
                        width: rx_len(*lw).max(0.0),
                        height: ry_len(*lh).max(0.0),
                    };
                    let resolved_radii = crate::layout::resolve_inset_radii(
                        **radii,
                        (ref_rect.width, ref_rect.height),
                        (rect.width, rect.height),
                        font_size,
                    );
                    let segs = rounded_rect_segments(rect, resolved_radii);
                    sample_polyline(&segs, (rect.x, rect.y), data.distance, true, font_size)
                }
                MotionBasicShape::Rect([top, right, bottom, left], radii) => {
                    let t = if *top == Length::Auto {
                        0.0
                    } else {
                        ry_len(*top)
                    };
                    let l = if *left == Length::Auto {
                        0.0
                    } else {
                        rx_len(*left)
                    };
                    let r = if *right == Length::Auto {
                        ref_rect.width
                    } else {
                        rx_len(*right)
                    }
                    .max(l);
                    let b = if *bottom == Length::Auto {
                        ref_rect.height
                    } else {
                        ry_len(*bottom)
                    }
                    .max(t);
                    let rect = Rect {
                        x: ref_rect.x + l,
                        y: ref_rect.y + t,
                        width: (r - l).max(0.0),
                        height: (b - t).max(0.0),
                    };
                    let resolved_radii = crate::layout::resolve_inset_radii(
                        **radii,
                        (ref_rect.width, ref_rect.height),
                        (rect.width, rect.height),
                        font_size,
                    );
                    let segs = rounded_rect_segments(rect, resolved_radii);
                    sample_polyline(&segs, (rect.x, rect.y), data.distance, true, font_size)
                }
                MotionBasicShape::Circle(radius, center) => {
                    let (cx, cy) = match center {
                        Some((x, y)) => (rx_len(*x), ry_len(*y)),
                        None => resolve_offset_start(data.position, ref_rect, box_rect, font_size),
                    };
                    let sides = [cx, ref_rect.width - cx, cy, ref_rect.height - cy];
                    let diag = ref_rect.width.hypot(ref_rect.height) / std::f32::consts::SQRT_2;
                    let r = shape_radius_px(*radius, &sides, diag, font_size);
                    if r <= 1e-6 {
                        ((ref_rect.x + cx, ref_rect.y + cy), FRAC_PI_2)
                    } else {
                        // circle starts at rightmost point (3 o'clock) and moves clockwise
                        let total = TAU * r;
                        let d = data
                            .distance
                            .resolve(total, font_size)
                            .unwrap_or(0.0)
                            .rem_euclid(total);
                        let theta = d / r;
                        (
                            (
                                ref_rect.x + cx + r * theta.cos(),
                                ref_rect.y + cy + r * theta.sin(),
                            ),
                            theta + FRAC_PI_2,
                        )
                    }
                }
                MotionBasicShape::Ellipse((radius_x, radius_y), center) => {
                    let (cx, cy) = match center {
                        Some((x, y)) => (rx_len(*x), ry_len(*y)),
                        None => resolve_offset_start(data.position, ref_rect, box_rect, font_size),
                    };
                    let rx = shape_radius_px(
                        *radius_x,
                        &[cx, ref_rect.width - cx],
                        ref_rect.width,
                        font_size,
                    );
                    let ry = shape_radius_px(
                        *radius_y,
                        &[cy, ref_rect.height - cy],
                        ref_rect.height,
                        font_size,
                    );
                    if rx <= 1e-6 && ry <= 1e-6 {
                        ((ref_rect.x + cx, ref_rect.y + cy), FRAC_PI_2)
                    } else {
                        let mut segs = Vec::with_capacity(128);
                        push_ellipse_arc(
                            &mut segs,
                            (ref_rect.x + cx, ref_rect.y + cy),
                            rx,
                            ry,
                            0.0,
                            TAU,
                            128,
                        );
                        sample_polyline(
                            &segs,
                            (ref_rect.x + cx + rx, ref_rect.y + cy),
                            data.distance,
                            true,
                            font_size,
                        )
                    }
                }
                MotionBasicShape::Polygon(points) => {
                    let resolved: Vec<(f32, f32)> = points
                        .iter()
                        .map(|(px, py)| (ref_rect.x + rx_len(*px), ref_rect.y + ry_len(*py)))
                        .collect();
                    let first = resolved
                        .first()
                        .copied()
                        .unwrap_or((ref_rect.x, ref_rect.y));
                    let mut segs = Vec::with_capacity(resolved.len());
                    if resolved.len() >= 2 {
                        for pair in resolved.windows(2) {
                            push_line_seg(&mut segs, pair[0], pair[1]);
                        }
                        push_line_seg(&mut segs, resolved[resolved.len() - 1], resolved[0]);
                    }
                    sample_polyline(&segs, first, data.distance, true, font_size)
                }
            }
        }
    };
    let rotate_angle = match data.rotate {
        OffsetRotate::Auto(extra) => tangent + extra,
        OffsetRotate::Fixed(angle) => angle,
    };
    let target_local_x = world_x - box_rect.x;
    let target_local_y = world_y - box_rect.y;
    // conjugate into transform-origin space so outer about(origin) gives translate*rotate*anchor
    let shift = Matrix::translate(target_local_x - origin.0, target_local_y - origin.1, 0.0);
    let rot = if rotate_angle.abs() > 1e-7 {
        Matrix::rotate((0.0, 0.0, 1.0), rotate_angle)
    } else {
        Matrix::IDENTITY
    };
    let anchor_delta = Matrix::translate(origin.0 - anchor.0, origin.1 - anchor.1, 0.0);
    Some(shift.multiply(&rot).multiply(&anchor_delta))
}

// composes css transforms 2 and motion path 1 ctm about transform-origin
#[cold]
#[inline(never)]
pub(crate) fn compose_element_transform(
    style: &crate::css::Style,
    box_rect: Rect,
    container: MotionContainerBox,
    font_size: f32,
) -> Option<Matrix> {
    if !style.has_transform() {
        return None;
    }
    let width = box_rect.width;
    let height = box_rect.height;
    let origin_x = style
        .transform_origin
        .0
        .resolve(width, font_size)
        .unwrap_or(width * 0.5);
    let origin_y = style
        .transform_origin
        .1
        .resolve(height, font_size)
        .unwrap_or(height * 0.5);
    let mut matrix = Matrix::IDENTITY;
    for list in [
        style.translate_property,
        style.rotate_property,
        style.scale_property,
    ]
    .into_iter()
    .flatten()
    {
        matrix = matrix.multiply(&list.matrix(width, height, font_size));
    }
    if let Some(motion) = style.motion_path {
        let data = motion.data();
        if let Some(offset_matrix) = eval_motion_path_about_origin(
            &data,
            box_rect,
            container,
            (origin_x, origin_y),
            font_size,
        ) {
            matrix = matrix.multiply(&offset_matrix);
        }
    }
    if let Some(list) = style.transform {
        matrix = matrix.multiply(&list.matrix(width, height, font_size));
    } else {
        let dx = style.translate.0.resolve(width, font_size).unwrap_or(0.0);
        let dy = style.translate.1.resolve(height, font_size).unwrap_or(0.0);
        if dx != 0.0 || dy != 0.0 {
            matrix = matrix.multiply(&Matrix::translate(dx, dy, 0.0));
        }
    }
    if matrix.is_identity() {
        None
    } else {
        Some(matrix.about(origin_x, origin_y))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn close(actual: (f32, f32), expected: (f32, f32)) -> bool {
        (actual.0 - expected.0).abs() < 1e-3 && (actual.1 - expected.1).abs() < 1e-3
    }

    fn matrix_of(value: &str) -> Matrix {
        parse_transform_list(value)
            .expect("transform should parse")
            .iter()
            .fold(Matrix::IDENTITY, |matrix, op| {
                matrix.multiply(&op.matrix(100.0, 50.0, 16.0))
            })
    }

    #[test]
    fn functions_compose_left_to_right_like_css() {
        let point = matrix_of("translate(10px, 5px) rotate(90deg)")
            .map_point(1.0, 0.0)
            .expect("point maps");
        assert!(close(point, (10.0, 6.0)), "{point:?}");
        let point = matrix_of("scale(2) translateX(50%)")
            .map_point(0.0, 0.0)
            .unwrap();
        assert!(close(point, (100.0, 0.0)), "{point:?}");
        let point = matrix_of("matrix(1, 0, 0, 1, 7, -3)")
            .map_point(1.0, 1.0)
            .unwrap();
        assert!(close(point, (8.0, -2.0)), "{point:?}");
        let point = matrix_of("skewX(45deg)").map_point(0.0, 10.0).unwrap();
        assert!(close(point, (10.0, 10.0)), "{point:?}");
        let point = matrix_of("rotate(0.25turn)").map_point(0.0, 1.0).unwrap();
        assert!(close(point, (-1.0, 0.0)), "{point:?}");
    }

    #[test]
    fn rejects_unknown_functions_and_bad_arguments() {
        assert!(parse_transform_list("rotate(45)").is_none());
        assert!(parse_transform_list("wobble(1)").is_none());
        assert!(parse_transform_list("scale(a)").is_none());
        assert!(parse_transform_list("translate(1px, 2px, 3px)").is_none());
        assert!(parse_transform_list(&"scale(1) ".repeat(17)).is_none());
    }

    #[test]
    fn inverse_mapping_undoes_affine_and_perspective_maps() {
        for value in [
            "rotate(30deg) scale(1.5, 0.5) translate(4px, -2px)",
            "perspective(400px) rotateY(40deg)",
            "skew(10deg, 20deg)",
        ] {
            let matrix = matrix_of(value);
            let screen = matrix.map_point(12.0, -7.0).expect("forward map");
            let local = matrix.unmap_point(screen.0, screen.1).expect("inverse map");
            assert!(close(local, (12.0, -7.0)), "{value}: {local:?}");
        }
        assert!(matrix_of("scale(0)").unmap_point(1.0, 1.0).is_none());
    }

    #[test]
    fn perspective_shrinks_receding_points_and_reports_back_faces() {
        let receding = matrix_of("perspective(100px) translateZ(-100px)");
        let point = receding.map_point(10.0, 0.0).unwrap();
        assert!(close(point, (5.0, 0.0)), "{point:?}");
        assert!(matrix_of("rotateY(180deg)").shows_back());
        assert!(!matrix_of("rotateY(20deg)").shows_back());
        assert!(!matrix_of("rotate(180deg)").shows_back());
        assert!((matrix_of("scale(3, 2)").max_scale() - 3.0).abs() < 1e-5);
    }

    #[test]
    fn map_point_z_orders_depth_and_shows_back_handles_off_origin_perspective() {
        let near = matrix_of("perspective(500px) translateZ(60px)")
            .map_point_z(0.0, 0.0)
            .expect("near maps");
        let far = matrix_of("perspective(500px) translateZ(-60px)")
            .map_point_z(0.0, 0.0)
            .expect("far maps");
        assert!(near.2 > far.2, "near={near:?} far={far:?}");

        let perspective = Matrix::perspective(500.0).about(500.0, 0.0);
        let turned_back = perspective
            .multiply(&Matrix::rotate((0.0, 1.0, 0.0), 100.0_f32.to_radians()).about(500.0, 0.0));
        let turned_front = perspective
            .multiply(&Matrix::rotate((0.0, 1.0, 0.0), 20.0_f32.to_radians()).about(500.0, 0.0));
        assert!(turned_back.shows_back());
        assert!(!turned_front.shows_back());
        assert!(!matrix_of("scaleX(-1)").shows_back());

        let flip = Matrix::rotate((0.0, 1.0, 0.0), std::f32::consts::PI).about(200.0, 200.0);
        let back_face = Matrix::perspective(600.0)
            .about(200.0, 200.0)
            .multiply(&flip)
            .multiply(&flip);
        assert!(!back_face.shows_back());
    }

    #[test]
    fn motion_path_parsers_and_shorthand_validate_grammar() {
        assert!(parse_offset_path("none").is_some());
        assert!(parse_offset_path(r#"path("M 0 0 L 100 0")"#).is_some());
        assert!(parse_offset_path("ray(90deg closest-side contain at 10px 20px)").is_some());
        assert!(parse_offset_path("circle(40px at 50% 50%) content-box").is_some());
        assert!(parse_offset_path("padding-box inset(10px round 4px)").is_some());
        assert!(parse_offset_path("xywh(10px 20px 80px 40px)").is_some());
        assert!(parse_offset_path("rect(10px 90px 50px 10px)").is_some());
        assert!(parse_offset_path("polygon(0 0, 100px 0, 100px 50px)").is_some());
        assert!(parse_offset_path("border-box").is_some());
        assert!(parse_offset_path("ray(90deg bogus)").is_none());
        assert!(parse_offset_path("ray(contain)").is_none());
        assert!(parse_offset_path("unknown(10px)").is_none());

        assert_eq!(parse_offset_rotate("auto"), Some(OffsetRotate::Auto(0.0)));
        assert_eq!(parse_offset_rotate("reverse"), Some(OffsetRotate::Auto(PI)));
        assert!(parse_offset_rotate("auto 45deg").is_some());
        assert!(parse_offset_rotate("45deg auto").is_some());
        assert!(parse_offset_rotate("auto reverse").is_none());
        assert!(parse_offset_rotate("45").is_none());

        assert!(parse_offset_distance("50%").is_some());
        assert!(parse_offset_distance("calc(25% + 10px)").is_some());
        assert!(parse_offset_distance("auto").is_none());

        assert!(parse_offset_anchor("auto").is_some());
        assert!(parse_offset_anchor("25% 75%").is_some());
        assert!(parse_offset_position("normal").is_some());
        assert!(parse_offset_position("auto").is_some());
        assert!(parse_offset_position("right 10px bottom 20px").is_some());

        let parts = parse_offset_shorthand_parts(
            r#"10px 20px path("M 0 0 L 100 0") 50% auto 90deg / 0% 0%"#,
        )
        .expect("full offset shorthand parses");
        assert_eq!(parts.position, "10px 20px");
        assert_eq!(parts.path, r#"path("M 0 0 L 100 0")"#);
        assert_eq!(parts.distance, "50%");
        assert_eq!(parts.rotate, "auto 90deg");
        assert_eq!(parts.anchor, "0% 0%");
        assert!(parse_offset_shorthand("auto 45deg").is_none());
        assert!(parse_offset_shorthand("auto / 50% 50% / 0 0").is_none());
    }

    #[test]
    fn motion_path_geometry_ray_sizes_shapes_and_open_vs_closed_wrapping() {
        let cb = MotionContainerBox::from_rect(Rect {
            x: 0.0,
            y: 0.0,
            width: 200.0,
            height: 100.0,
        });
        let item = Rect {
            x: 0.0,
            y: 0.0,
            width: 20.0,
            height: 10.0,
        };
        let origin = (10.0, 5.0);

        // open path clamps >100% and <0%
        let open_data = MotionPathData {
            path: parse_offset_path(r#"path("M 0 0 L 100 0")"#).unwrap(),
            distance: Length::percent(150.0),
            rotate: OffsetRotate::Fixed(0.0),
            anchor: OffsetAnchor::Auto,
            position: OffsetPosition::Normal,
        };
        let m_open = eval_motion_path_about_origin(&open_data, item, cb, origin, 16.0)
            .unwrap()
            .about(origin.0, origin.1);
        assert!(close(m_open.map_point(10.0, 5.0).unwrap(), (100.0, 0.0)));

        // closed path wraps 125% -> 25% around 100x100 square (perimeter 400 -> (100, 0))
        let closed_data = MotionPathData {
            path: parse_offset_path(r#"path("M 0 0 L 100 0 L 100 100 L 0 100 Z")"#).unwrap(),
            distance: Length::percent(125.0),
            rotate: OffsetRotate::Fixed(0.0),
            anchor: OffsetAnchor::Auto,
            position: OffsetPosition::Normal,
        };
        let m_closed = eval_motion_path_about_origin(&closed_data, item, cb, origin, 16.0)
            .unwrap()
            .about(origin.0, origin.1);
        assert!(close(m_closed.map_point(10.0, 5.0).unwrap(), (100.0, 0.0)));

        // ray(90deg closest-side contain) from center (100, 50) in 200x100: closest-side=50, contain reduces by 0.5*20=10 -> 40
        let ray_data = MotionPathData {
            path: parse_offset_path("ray(90deg closest-side contain)").unwrap(),
            distance: Length::percent(100.0),
            rotate: OffsetRotate::Fixed(0.0),
            anchor: OffsetAnchor::Auto,
            position: OffsetPosition::Normal,
        };
        let m_ray = eval_motion_path_about_origin(&ray_data, item, cb, origin, 16.0)
            .unwrap()
            .about(origin.0, origin.1);
        assert!(close(m_ray.map_point(10.0, 5.0).unwrap(), (140.0, 50.0)));

        // circle starts at 3 o'clock and moves clockwise: 25% lands at 6 o'clock (100, 90)
        let circle_data = MotionPathData {
            path: parse_offset_path("circle(40px at 100px 50px)").unwrap(),
            distance: Length::percent(25.0),
            rotate: OffsetRotate::Fixed(0.0),
            anchor: OffsetAnchor::Auto,
            position: OffsetPosition::Normal,
        };
        let m_circle = eval_motion_path_about_origin(&circle_data, item, cb, origin, 16.0)
            .unwrap()
            .about(origin.0, origin.1);
        assert!(close(m_circle.map_point(10.0, 5.0).unwrap(), (100.0, 90.0)));
    }
}
