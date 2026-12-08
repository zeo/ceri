// clip-path basic shapes and geometry boxes: parsed into a handle the copyable computed style
// can hold, then resolved against the reference box once layout knows its geometry

use crate::border::{CornerLengths, SQUARE_CORNERS};
use crate::css::{Length, parse_length, split_top_level, split_words};
use crate::layout::{CornerRadii, Rect};
use std::cell::RefCell;
use std::rc::Rc;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum ReferenceBox {
    Border,
    Padding,
    Content,
    Margin,
}

#[derive(Clone, Copy, Debug)]
pub(crate) struct ClipBoxes {
    pub(crate) width: f32,
    pub(crate) height: f32,
    // top, right, bottom, left
    pub(crate) border: [f32; 4],
    pub(crate) padding: [f32; 4],
    pub(crate) margin: [f32; 4],
    pub(crate) radii: CornerRadii,
}

#[derive(Clone, Copy, Debug, PartialEq)]
enum Radius {
    Length(Length),
    ClosestSide,
    FarthestSide,
}

#[derive(Debug, PartialEq)]
enum Shape {
    BoxOnly,
    // top, right, bottom and left
    Inset([Length; 4], Box<CornerLengths>),
    // x, y, width, height
    Xywh([Length; 4], Box<CornerLengths>),
    // top, right, bottom, left (auto -> 0 for top/left, 100% for right/bottom)
    Rect([Length; 4], Box<CornerLengths>),
    Circle(Radius, (Length, Length)),
    Ellipse((Radius, Radius), (Length, Length)),
    Polygon {
        even_odd: bool,
        points: Vec<(Length, Length)>,
    },
    Path {
        even_odd: bool,
        segments: Rc<[crate::svg::Segment]>,
    },
}

#[derive(Debug, PartialEq)]
struct ClipSpec {
    reference_box: ReferenceBox,
    shape: Shape,
}

// a resolved clip relative to the border box corner
#[derive(Clone, Debug, PartialEq)]
pub(crate) enum ClipRegion {
    // circles and ellipses are rounded rects whose radii meet
    Rounded(Rect, CornerRadii),
    Polygon {
        even_odd: bool,
        points: Rc<[(f32, f32)]>,
    },
    Path {
        even_odd: bool,
        offset: (f32, f32),
        segments: Rc<[crate::svg::Segment]>,
    },
}

impl ClipRegion {
    // nothing inside it paints or takes the pointer, as with the inset(50%) hiding idiom
    pub(crate) fn is_empty(&self) -> bool {
        match self {
            Self::Rounded(rect, _) => rect.width <= 0.0 || rect.height <= 0.0,
            Self::Polygon { points, .. } => points.len() < 3,
            Self::Path { segments, .. } => segments.is_empty(),
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub(crate) struct ClipPath(u32);

// coverage walks every edge per pixel, so a polygon stays small enough to paint
const MAX_POLYGON_POINTS: usize = 256;

thread_local! {
    static CLIP_PATHS: RefCell<crate::intern::Table<ClipSpec>> =
        RefCell::new(crate::intern::Table::new());
}

fn parse_reference_box(word: &str) -> Option<ReferenceBox> {
    match word.to_ascii_lowercase().as_str() {
        "border-box" | "fill-box" | "stroke-box" | "view-box" => Some(ReferenceBox::Border),
        "padding-box" => Some(ReferenceBox::Padding),
        "content-box" => Some(ReferenceBox::Content),
        "margin-box" => Some(ReferenceBox::Margin),
        _ => None,
    }
}

fn inset_radii(radii: CornerRadii, inset: [f32; 4]) -> CornerRadii {
    // inset: top, right, bottom, left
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

fn outset_radii(radii: CornerRadii, outset: [f32; 4]) -> CornerRadii {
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

impl ClipPath {
    // a basic shape and/or geometry reference box; none and url() are handled by the caller
    pub(crate) fn parse(value: &str) -> Option<Self> {
        let source = value.trim();
        if source.is_empty() {
            return None;
        }
        if let Some(id) = CLIP_PATHS.with(|paths| paths.borrow().find(source)) {
            return Some(Self(id));
        }
        let mut shape = None;
        let mut reference_box = None;
        for word in split_words(source) {
            if let Some(box_kind) = parse_reference_box(word) {
                if reference_box.is_some() {
                    return None;
                }
                reference_box = Some(box_kind);
                continue;
            }
            let (name, arguments) = word.split_once('(')?;
            let arguments = arguments.strip_suffix(')')?;
            if shape.is_some() {
                return None;
            }
            shape = Some(match name.to_ascii_lowercase().as_str() {
                "inset" => parse_inset(arguments)?,
                "xywh" => parse_xywh(arguments)?,
                "rect" => parse_rect(arguments)?,
                "circle" => {
                    let (radii, center) = parse_radii_at(arguments)?;
                    match radii.as_slice() {
                        [] => Shape::Circle(Radius::ClosestSide, center),
                        [radius] => Shape::Circle(*radius, center),
                        _ => return None,
                    }
                }
                "ellipse" => {
                    let (radii, center) = parse_radii_at(arguments)?;
                    match radii.as_slice() {
                        [] => Shape::Ellipse((Radius::ClosestSide, Radius::ClosestSide), center),
                        [x, y] => Shape::Ellipse((*x, *y), center),
                        _ => return None,
                    }
                }
                "polygon" => parse_polygon(arguments)?,
                "path" => parse_path_shape(arguments)?,
                _ => return None,
            });
        }
        let spec = match (shape, reference_box) {
            (Some(shape), rbox) => ClipSpec {
                reference_box: rbox.unwrap_or(ReferenceBox::Border),
                shape,
            },
            (None, Some(rbox)) => ClipSpec {
                reference_box: rbox,
                shape: Shape::BoxOnly,
            },
            (None, None) => return None,
        };
        let spec = Rc::new(spec);
        Some(Self(
            CLIP_PATHS.with(|paths| paths.borrow_mut().insert(source, spec)),
        ))
    }

    // css 2.1 clip accepts `auto` or `rect(t, r, b, l)` with spaces or commas
    pub(crate) fn parse_legacy_clip(value: &str) -> Option<Option<Self>> {
        let source = value.trim();
        if source.eq_ignore_ascii_case("auto") {
            return Some(None);
        }
        let rest = source
            .get(..5)
            .filter(|prefix| prefix.eq_ignore_ascii_case("rect("))
            .map(|_| &source[5..])?;
        let inner = rest.strip_suffix(')')?;
        let key = format!("__legacy_clip:{source}");
        if let Some(id) = CLIP_PATHS.with(|paths| paths.borrow().find(&key)) {
            return Some(Some(Self(id)));
        }
        let parts: Vec<&str> = if inner.contains(',') {
            inner.split(',').map(str::trim).collect()
        } else {
            split_words(inner)
        };
        let [t, r, b, l] = parts.as_slice() else {
            return None;
        };
        let coord = |word: &str| {
            if word.eq_ignore_ascii_case("auto") {
                Some(Length::Auto)
            } else {
                parse_length(word).filter(|len| !matches!(len, Length::Auto | Length::Percent(_)))
            }
        };
        let spec = Rc::new(ClipSpec {
            reference_box: ReferenceBox::Border,
            shape: Shape::Rect(
                [coord(t)?, coord(r)?, coord(b)?, coord(l)?],
                Box::new(SQUARE_CORNERS),
            ),
        });
        let id = CLIP_PATHS.with(|paths| paths.borrow_mut().insert(&key, spec));
        Some(Some(Self(id)))
    }

    #[cfg(test)]
    pub(crate) fn resolve(self, width: f32, height: f32, font_size: f32) -> Option<ClipRegion> {
        self.resolve_in_boxes(
            ClipBoxes {
                width,
                height,
                border: [0.0; 4],
                padding: [0.0; 4],
                margin: [0.0; 4],
                radii: [(0.0, 0.0); 4],
            },
            font_size,
        )
    }

    // percentages of x run along the reference box width and of y down its height; a circle's
    // radius resolves against the reference box diagonal over the square root of two
    pub(crate) fn resolve_in_boxes(self, boxes: ClipBoxes, font_size: f32) -> Option<ClipRegion> {
        let spec = CLIP_PATHS.with(|paths| paths.borrow().get(self.0))?;
        let (ref_rect, ref_radii) = match spec.reference_box {
            ReferenceBox::Border => (
                Rect {
                    x: 0.0,
                    y: 0.0,
                    width: boxes.width.max(0.0),
                    height: boxes.height.max(0.0),
                },
                boxes.radii,
            ),
            ReferenceBox::Padding => (
                Rect {
                    x: boxes.border[3],
                    y: boxes.border[0],
                    width: (boxes.width - boxes.border[3] - boxes.border[1]).max(0.0),
                    height: (boxes.height - boxes.border[0] - boxes.border[2]).max(0.0),
                },
                inset_radii(boxes.radii, boxes.border),
            ),
            ReferenceBox::Content => {
                let inset = [
                    boxes.border[0] + boxes.padding[0],
                    boxes.border[1] + boxes.padding[1],
                    boxes.border[2] + boxes.padding[2],
                    boxes.border[3] + boxes.padding[3],
                ];
                (
                    Rect {
                        x: inset[3],
                        y: inset[0],
                        width: (boxes.width - inset[3] - inset[1]).max(0.0),
                        height: (boxes.height - inset[0] - inset[2]).max(0.0),
                    },
                    inset_radii(boxes.radii, inset),
                )
            }
            ReferenceBox::Margin => (
                Rect {
                    x: -boxes.margin[3],
                    y: -boxes.margin[0],
                    width: (boxes.width + boxes.margin[3] + boxes.margin[1]).max(0.0),
                    height: (boxes.height + boxes.margin[0] + boxes.margin[2]).max(0.0),
                },
                outset_radii(boxes.radii, boxes.margin),
            ),
        };
        let (ox, oy, width, height) = (ref_rect.x, ref_rect.y, ref_rect.width, ref_rect.height);
        let x = |length: Length| length.resolve(width, font_size).unwrap_or(0.0);
        let y = |length: Length| length.resolve(height, font_size).unwrap_or(0.0);
        let ellipse = |(center_x, center_y): (f32, f32), radius_x: f32, radius_y: f32| {
            let rect = Rect {
                x: ox + center_x - radius_x,
                y: oy + center_y - radius_y,
                width: radius_x * 2.0,
                height: radius_y * 2.0,
            };
            ClipRegion::Rounded(rect, [(radius_x, radius_y); 4])
        };
        Some(match &spec.shape {
            Shape::BoxOnly => ClipRegion::Rounded(ref_rect, ref_radii),
            Shape::Inset([top, right, bottom, left], radii) => {
                let rect = Rect {
                    x: ox + x(*left),
                    y: oy + y(*top),
                    width: (width - x(*left) - x(*right)).max(0.0),
                    height: (height - y(*top) - y(*bottom)).max(0.0),
                };
                let radii = crate::layout::resolve_corner_radii(
                    **radii,
                    rect.width,
                    rect.height,
                    font_size,
                );
                ClipRegion::Rounded(rect, radii)
            }
            Shape::Xywh([lx, ly, lw, lh], radii) => {
                let rect = Rect {
                    x: ox + x(*lx),
                    y: oy + y(*ly),
                    width: x(*lw).max(0.0),
                    height: y(*lh).max(0.0),
                };
                let radii = crate::layout::resolve_corner_radii(
                    **radii,
                    rect.width,
                    rect.height,
                    font_size,
                );
                ClipRegion::Rounded(rect, radii)
            }
            Shape::Rect([top, right, bottom, left], radii) => {
                let t = if *top == Length::Auto { 0.0 } else { y(*top) };
                let l = if *left == Length::Auto { 0.0 } else { x(*left) };
                let r = if *right == Length::Auto {
                    width
                } else {
                    x(*right)
                }
                .max(l);
                let b = if *bottom == Length::Auto {
                    height
                } else {
                    y(*bottom)
                }
                .max(t);
                let rect = Rect {
                    x: ox + l,
                    y: oy + t,
                    width: (r - l).max(0.0),
                    height: (b - t).max(0.0),
                };
                let radii = crate::layout::resolve_corner_radii(
                    **radii,
                    rect.width,
                    rect.height,
                    font_size,
                );
                ClipRegion::Rounded(rect, radii)
            }
            Shape::Circle(radius, (center_x, center_y)) => {
                let center = (x(*center_x), y(*center_y));
                let sides = [center.0, width - center.0, center.1, height - center.1];
                let reference = width.hypot(height) / std::f32::consts::SQRT_2;
                let radius = extent(*radius, &sides, reference, font_size);
                ellipse(center, radius, radius)
            }
            Shape::Ellipse((radius_x, radius_y), (center_x, center_y)) => {
                let center = (x(*center_x), y(*center_y));
                let radius_x = extent(*radius_x, &[center.0, width - center.0], width, font_size);
                let radius_y = extent(*radius_y, &[center.1, height - center.1], height, font_size);
                ellipse(center, radius_x, radius_y)
            }
            Shape::Polygon { even_odd, points } => ClipRegion::Polygon {
                even_odd: *even_odd,
                points: points
                    .iter()
                    .map(|(px, py)| (ox + x(*px), oy + y(*py)))
                    .collect(),
            },
            Shape::Path { even_odd, segments } => ClipRegion::Path {
                even_odd: *even_odd,
                offset: (ox, oy),
                segments: Rc::clone(segments),
            },
        })
    }
}

fn extent(radius: Radius, sides: &[f32], reference: f32, font_size: f32) -> f32 {
    let distances = sides.iter().map(|side| side.abs());
    match radius {
        Radius::Length(length) => length.resolve(reference, font_size).unwrap_or(0.0),
        Radius::ClosestSide => distances.fold(f32::INFINITY, f32::min),
        Radius::FarthestSide => distances.fold(0.0, f32::max),
    }
    .max(0.0)
}

fn length(word: &str) -> Option<Length> {
    parse_length(word).filter(|length| *length != Length::Auto)
}

fn split_round(arguments: &str) -> Option<(Vec<&str>, CornerLengths)> {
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

fn parse_inset(arguments: &str) -> Option<Shape> {
    let (edges, radii) = split_round(arguments)?;
    let edges = edges
        .iter()
        .map(|word| length(word))
        .collect::<Option<Vec<_>>>()?;
    Some(Shape::Inset(
        crate::border::expand(&edges)?,
        Box::new(radii),
    ))
}

fn parse_xywh(arguments: &str) -> Option<Shape> {
    let (coords, radii) = split_round(arguments)?;
    let [lx, ly, lw, lh] = coords.as_slice() else {
        return None;
    };
    let lx = length(lx)?;
    let ly = length(ly)?;
    let lw = length(lw).filter(|l| l.resolve(1.0, 16.0).is_none_or(|px| px >= 0.0))?;
    let lh = length(lh).filter(|l| l.resolve(1.0, 16.0).is_none_or(|px| px >= 0.0))?;
    Some(Shape::Xywh([lx, ly, lw, lh], Box::new(radii)))
}

fn parse_rect(arguments: &str) -> Option<Shape> {
    let (coords, radii) = split_round(arguments)?;
    let [t, r, b, l] = coords.as_slice() else {
        return None;
    };
    let coord = |word: &str| {
        if word.eq_ignore_ascii_case("auto") {
            Some(Length::Auto)
        } else {
            length(word)
        }
    };
    Some(Shape::Rect(
        [coord(t)?, coord(r)?, coord(b)?, coord(l)?],
        Box::new(radii),
    ))
}

fn parse_path_shape(arguments: &str) -> Option<Shape> {
    let trimmed = arguments.trim();
    let (even_odd, path_str) = if let Some((head, tail)) = trimmed.split_once(',') {
        let rule = head.trim().to_ascii_lowercase();
        let even_odd = match rule.as_str() {
            "evenodd" => true,
            "nonzero" => false,
            _ => return None,
        };
        (even_odd, tail.trim())
    } else {
        (false, trimmed)
    };
    let unquoted = path_str
        .strip_prefix('"')
        .and_then(|s| s.strip_suffix('"'))
        .or_else(|| {
            path_str
                .strip_prefix('\'')
                .and_then(|s| s.strip_suffix('\''))
        })?;
    let segments: Rc<[crate::svg::Segment]> = Rc::from(crate::svg::parse_path(unquoted));
    (!segments.is_empty()).then_some(Shape::Path { even_odd, segments })
}

// the radius words, then the position after `at`, centered when absent
fn parse_radii_at(arguments: &str) -> Option<(Vec<Radius>, (Length, Length))> {
    let words = split_words(arguments);
    let at = words
        .iter()
        .position(|word| word.eq_ignore_ascii_case("at"));
    let (radii, position) = words.split_at(at.unwrap_or(words.len()));
    let radii = radii
        .iter()
        .map(|word| match word.to_ascii_lowercase().as_str() {
            "closest-side" => Some(Radius::ClosestSide),
            "farthest-side" => Some(Radius::FarthestSide),
            _ => length(word)
                .filter(|length| length.resolve(1.0, 16.0).is_none_or(|px| px >= 0.0))
                .map(Radius::Length),
        })
        .collect::<Option<Vec<_>>>()?;
    let center = match position {
        [] => (Length::percent(50.0), Length::percent(50.0)),
        [_, position @ ..] => crate::css::parse_background_position(&position.join(" "))?,
    };
    Some((radii, center))
}

fn parse_polygon(arguments: &str) -> Option<Shape> {
    let mut parts = split_top_level(arguments);
    let rule = parts.first()?.trim().to_ascii_lowercase();
    let even_odd = rule == "evenodd";
    if even_odd || rule == "nonzero" {
        parts.remove(0);
    }
    if parts.is_empty() || parts.len() > MAX_POLYGON_POINTS {
        return None;
    }
    let points = parts
        .into_iter()
        .map(|part| match split_words(part).as_slice() {
            [px, py] => Some((length(px)?, length(py)?)),
            _ => None,
        })
        .collect::<Option<Vec<_>>>()?;
    Some(Shape::Polygon { even_odd, points })
}

fn edges(points: &[(f32, f32)]) -> impl Iterator<Item = ((f32, f32), (f32, f32))> + '_ {
    points
        .iter()
        .copied()
        .zip(points.iter().copied().cycle().skip(1))
}

pub(crate) fn polygon_contains(points: &[(f32, f32)], even_odd: bool, point: (f32, f32)) -> bool {
    let winding: i32 = edges(points)
        .filter(|(from, to)| (from.1 <= point.1) != (to.1 <= point.1))
        .filter(|(from, to)| {
            from.0 + (point.1 - from.1) / (to.1 - from.1) * (to.0 - from.0) > point.0
        })
        .map(|(from, to)| if to.1 > from.1 { 1 } else { -1 })
        .sum();
    if even_odd {
        winding % 2 != 0
    } else {
        winding != 0
    }
}

// one pixel of feathering across each edge, matching the rounded masks
pub(crate) fn polygon_coverage(points: &[(f32, f32)], even_odd: bool, point: (f32, f32)) -> f32 {
    let nearest = edges(points)
        .map(|(from, to)| {
            let along = (to.0 - from.0, to.1 - from.1);
            let length = along.0 * along.0 + along.1 * along.1;
            let t = if length > 0.0 {
                (((point.0 - from.0) * along.0 + (point.1 - from.1) * along.1) / length)
                    .clamp(0.0, 1.0)
            } else {
                0.0
            };
            (point.0 - from.0 - along.0 * t).hypot(point.1 - from.1 - along.1 * t)
        })
        .fold(f32::INFINITY, f32::min);
    let distance = if polygon_contains(points, even_odd, point) {
        -nearest
    } else {
        nearest
    };
    (0.5 - distance).clamp(0.0, 1.0)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn region(value: &str, width: f32, height: f32) -> Option<ClipRegion> {
        ClipPath::parse(value)?.resolve(width, height, 16.0)
    }

    #[test]
    fn resolves_basic_shapes_against_the_border_box() {
        let rect = |x, y, width, height| Rect {
            x,
            y,
            width,
            height,
        };
        assert_eq!(
            region("inset(10px 20%)", 100.0, 50.0),
            Some(ClipRegion::Rounded(
                rect(20.0, 10.0, 60.0, 30.0),
                SQUARE_CORNERS_PX
            ))
        );
        assert_eq!(
            region("inset(50%)", 100.0, 50.0),
            Some(ClipRegion::Rounded(
                rect(50.0, 25.0, 0.0, 0.0),
                SQUARE_CORNERS_PX
            ))
        );
        let Some(ClipRegion::Rounded(_, radii)) = region("inset(0 round 4px 8px)", 100.0, 50.0)
        else {
            panic!("inset with radii")
        };
        assert_eq!(radii, [(4.0, 4.0), (8.0, 8.0), (4.0, 4.0), (8.0, 8.0)]);
        assert_eq!(
            region("circle()", 100.0, 40.0),
            Some(ClipRegion::Rounded(
                rect(30.0, 0.0, 40.0, 40.0),
                [(20.0, 20.0); 4]
            ))
        );
        let Some(ClipRegion::Rounded(circle, _)) =
            region("circle(50% at left top) border-box", 60.0, 80.0)
        else {
            panic!("circle at a corner")
        };
        let radius = 50.0 / std::f32::consts::SQRT_2;
        assert!((circle.width - radius * 2.0).abs() < 0.01 && circle.x == -circle.width / 2.0);
        assert_eq!(
            region("ellipse(farthest-side 10px at 25% 50%)", 100.0, 40.0),
            Some(ClipRegion::Rounded(
                rect(-50.0, 10.0, 150.0, 20.0),
                [(75.0, 10.0); 4]
            ))
        );
        assert_eq!(
            region(
                "polygon(0 0, calc(100% - 14px) 0, 100% 14px, 100% 100%, 0 100%)",
                200.0,
                44.0
            ),
            Some(ClipRegion::Polygon {
                even_odd: false,
                points: Rc::from([
                    (0.0, 0.0),
                    (186.0, 0.0),
                    (200.0, 14.0),
                    (200.0, 44.0),
                    (0.0, 44.0)
                ]),
            })
        );
        assert_eq!(
            region("xywh(10px 20% 40px 50% round 4px)", 100.0, 40.0),
            Some(ClipRegion::Rounded(
                rect(10.0, 8.0, 40.0, 20.0),
                [(4.0, 4.0); 4]
            ))
        );
        assert_eq!(
            region("rect(5px auto auto 10px)", 100.0, 40.0),
            Some(ClipRegion::Rounded(
                rect(10.0, 5.0, 90.0, 35.0),
                SQUARE_CORNERS_PX
            ))
        );
        assert!(matches!(
            region(r#"path("M 0 0 L 20 0 L 20 20 Z")"#, 100.0, 40.0),
            Some(ClipRegion::Path {
                even_odd: false,
                ..
            })
        ));
        assert_eq!(
            ClipPath::parse("padding-box circle()")
                .expect("padding-box")
                .resolve_in_boxes(
                    ClipBoxes {
                        width: 100.0,
                        height: 60.0,
                        border: [10.0, 10.0, 10.0, 10.0],
                        padding: [5.0; 4],
                        margin: [0.0; 4],
                        radii: SQUARE_CORNERS_PX,
                    },
                    16.0
                ),
            Some(ClipRegion::Rounded(
                rect(30.0, 10.0, 40.0, 40.0),
                [(20.0, 20.0); 4]
            ))
        );
        for invalid in [
            "none",
            "url(#mask)",
            "inset()",
            "circle(-5px)",
            "polygon(evenodd)",
            "border-box padding-box circle()",
            "circle() ellipse()",
            "xywh(0 0 -10px 10px)",
            r#"path("")"#,
        ] {
            assert_eq!(region(invalid, 10.0, 10.0), None, "{invalid}");
        }
    }

    const SQUARE_CORNERS_PX: CornerRadii = [(0.0, 0.0); 4];

    #[test]
    fn polygons_contain_points_by_their_fill_rule() {
        // a square drawn twice around, which nonzero fills and evenodd leaves hollow
        let twice = [(0.0, 0.0), (10.0, 0.0), (10.0, 10.0), (0.0, 10.0)].repeat(2);
        assert!(polygon_contains(&twice, false, (5.0, 5.0)));
        assert!(!polygon_contains(&twice, true, (5.0, 5.0)));
        let corner_cut = [
            (0.0, 0.0),
            (6.0, 0.0),
            (10.0, 4.0),
            (10.0, 10.0),
            (0.0, 10.0),
        ];
        assert!(!polygon_contains(&corner_cut, false, (9.5, 0.5)));
        assert_eq!(polygon_coverage(&corner_cut, false, (5.0, 5.0)), 1.0);
        assert_eq!(polygon_coverage(&corner_cut, false, (9.5, 0.5)), 0.0);
        assert_eq!(polygon_coverage(&corner_cut, false, (0.0, 5.0)), 0.5);
    }
}
