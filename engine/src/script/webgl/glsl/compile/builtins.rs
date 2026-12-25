// the GLSL ES built-in functions: componentwise math on floats and integers, geometry, matrix
// functions, vector relations, derivatives taken across a quad's lanes, and texture lookups

use super::super::code::{Function, Op, Word};
use super::super::exec::{LANES, Lod, Machine, SamplerKind};
use super::{BOOL, Base, Compiler, FLOAT, INT, Result, Stage, Ty, UINT, Value, copy, of_f32};

// the work that makes the arguments a built-in reads, and the slots they are in
fn parts(values: Vec<Value>) -> (Vec<Op>, Vec<(usize, Ty)>, bool) {
    let constant = values.iter().all(|value| value.constant);
    let mut ops = Vec::new();
    let mut slots = Vec::new();
    for value in values {
        slots.push((value.slot, value.ty));
        ops.extend(value.code);
    }
    (ops, slots, constant)
}

// the slots a built-in reads, as starts and lengths
fn reads(slots: &[(usize, Ty)]) -> Vec<(usize, usize)> {
    slots.iter().map(|(slot, ty)| (*slot, ty.slots())).collect()
}

fn is_gen_float(ty: &Ty) -> bool {
    matches!(ty, Ty::Vec(Base::Float, _))
}

fn round_even(value: f32) -> f32 {
    let rounded = value.round();
    if (value - value.trunc()).abs() == 0.5 && rounded % 2.0 != 0.0 {
        rounded - value.signum()
    } else {
        rounded
    }
}

fn to_half(value: f32) -> u32 {
    let bits = value.to_bits();
    let sign = (bits >> 16) & 0x8000;
    let exponent = ((bits >> 23) & 0xff) as i32;
    let mantissa = bits & 0x7f_ffff;
    if exponent == 0xff {
        return sign | 0x7c00 | if mantissa != 0 { 0x200 } else { 0 };
    }
    let half_exponent = exponent - 127 + 15;
    if half_exponent >= 0x1f {
        return sign | 0x7c00;
    }
    if half_exponent <= 0 {
        if half_exponent < -10 {
            return sign;
        }
        let mantissa = mantissa | 0x80_0000;
        return sign | (mantissa >> (14 - half_exponent));
    }
    sign | ((half_exponent as u32) << 10) | (mantissa >> 13)
}

fn from_half(half: u32) -> f32 {
    let sign = if half & 0x8000 != 0 { -1.0 } else { 1.0 };
    let exponent = ((half >> 10) & 0x1f) as i32;
    let mantissa = (half & 0x3ff) as f32;
    sign * match exponent {
        0 => mantissa * 2f32.powi(-24),
        0x1f if mantissa == 0.0 => f32::INFINITY,
        0x1f => f32::NAN,
        _ => (1.0 + mantissa / 1024.0) * 2f32.powi(exponent - 15),
    }
}

// the arguments' work, then the built-in's own
fn work(mut ops: Vec<Op>, own: Op) -> Option<Op> {
    ops.push(own);
    Some(Op::All(ops))
}

impl Compiler {
    // a function worked out for each component from the arguments' slots, where a scalar argument
    // spreads over the vector size of the result; it gives the slot of its result
    fn component_map(
        &mut self,
        values: Vec<Value>,
        result: Base,
        mut f: impl FnMut(&mut Compiler, &mut Vec<Op>, [usize; 3]) -> usize,
    ) -> Value {
        let size = values
            .iter()
            .map(|value| value.ty.size())
            .max()
            .unwrap_or(1);
        let (mut ops, slots, constant) = parts(values);
        let out = self.allocate(usize::from(size));
        for component in 0..usize::from(size) {
            let mut arguments = [0; 3];
            for (argument, (slot, ty)) in arguments.iter_mut().zip(&slots) {
                *argument = slot + if ty.size() == 1 { 0 } else { component };
            }
            let value = f(self, &mut ops, arguments);
            ops.push(copy(value, out + component));
        }
        Value {
            ty: Ty::Vec(result, size),
            slot: out,
            constant,
            code: Some(Op::All(ops)),
        }
    }

    fn call_function(&mut self, ops: &mut Vec<Op>, function: Function, from: [usize; 2]) -> usize {
        let out = self.allocate(1);
        ops.push(Op::Call(function, out, from));
        out
    }

    fn absolute(&mut self, ops: &mut Vec<Op>, from: usize) -> usize {
        let rest = self.word(!(1 << 31));
        self.step(ops, Word::And, [from, rest, 0])
    }

    // held between two values, the lower where it is not a number
    fn held(&mut self, ops: &mut Vec<Op>, [value, low, high]: [usize; 3]) -> usize {
        let raised = self.step(ops, Word::Max, [value, low, 0]);
        self.step(ops, Word::Min, [raised, high, 0])
    }

    // a function of words per component, for integers, with the result's base given
    fn word_map(
        &mut self,
        values: Vec<Value>,
        result: Base,
        f: impl Fn(&[u32]) -> u32 + Send + Sync + 'static,
    ) -> Value {
        let size = values
            .iter()
            .map(|value| value.ty.size())
            .max()
            .unwrap_or(1);
        let (mut ops, slots, constant) = parts(values);
        let out = self.allocate(usize::from(size));
        let sources: Vec<(usize, bool)> = slots
            .iter()
            .map(|(slot, ty)| (*slot, ty.size() == 1))
            .collect();
        let writes = vec![(out, usize::from(size))];
        ops.push(Self::host(reads(&slots), writes, move |m| {
            let mut arguments = [0_u32; 3];
            for component in 0..usize::from(size) {
                for lane in 0..LANES {
                    for (index, (slot, spread)) in sources.iter().enumerate() {
                        arguments[index] = m.get(slot + if *spread { 0 } else { component }, lane);
                    }
                    let value = f(&arguments[..sources.len()]);
                    m.set(out + component, lane, value);
                }
            }
        }));
        Value {
            ty: Ty::Vec(result, size),
            slot: out,
            constant,
            code: Some(Op::All(ops)),
        }
    }

    // a whole-vector function of floats producing a fixed number of floats
    fn vector_function(
        &mut self,
        values: Vec<Value>,
        result: Ty,
        f: impl Fn(&[&[f32]], &mut [f32]) + Send + Sync + 'static,
    ) -> Value {
        let count = result.slots();
        let (mut ops, slots, constant) = parts(values);
        let out = self.allocate(count);
        let sizes = reads(&slots);
        ops.push(Self::host(reads(&slots), vec![(out, count)], move |m| {
            // a matrix has at most 16 components, and no function takes more than 3 arguments
            let mut output = [0.0_f32; 16];
            let mut storage = [[0.0_f32; 16]; 3];
            for lane in 0..LANES {
                for (argument, (slot, size)) in storage.iter_mut().zip(&sizes) {
                    for (index, value) in argument.iter_mut().enumerate().take(*size) {
                        *value = m.float(slot + index, lane);
                    }
                }
                let arguments: [&[f32]; 3] = std::array::from_fn(|index| {
                    sizes
                        .get(index)
                        .map_or(&[][..], |(_, size)| &storage[index][..*size])
                });
                f(&arguments[..sizes.len()], &mut output[..count]);
                for (index, value) in output[..count].iter().enumerate() {
                    m.set_float(out + index, lane, *value);
                }
            }
        }));
        Value {
            ty: result,
            slot: out,
            constant,
            code: Some(Op::All(ops)),
        }
    }

    fn check(&self, valid: bool, name: &str) -> Result<()> {
        if valid {
            Ok(())
        } else {
            self.fail(format!("'{name}' : no matching overloaded function found"))
        }
    }

    pub(crate) fn builtin(&mut self, name: &str, values: Vec<Value>) -> Result<Value> {
        let types: Vec<Ty> = values.iter().map(|value| value.ty.clone()).collect();
        let count = values.len();
        let es3 = self.version >= 300;
        let same_or_scalar = |index: usize| types[index] == types[0] || types[index] == FLOAT;
        let unary: Option<fn(f32) -> f32> = match name {
            "sin" => Some(f32::sin),
            "cos" => Some(f32::cos),
            "tan" => Some(f32::tan),
            "asin" => Some(f32::asin),
            "acos" => Some(f32::acos),
            "exp" => Some(f32::exp),
            "log" => Some(f32::ln),
            "exp2" => Some(f32::exp2),
            "log2" => Some(f32::log2),
            "sinh" if es3 => Some(f32::sinh),
            "cosh" if es3 => Some(f32::cosh),
            "tanh" if es3 => Some(f32::tanh),
            "asinh" if es3 => Some(f32::asinh),
            "acosh" if es3 => Some(f32::acosh),
            "atanh" if es3 => Some(f32::atanh),
            "round" if es3 => Some(f32::round),
            "roundEven" if es3 => Some(round_even),
            _ => None,
        };
        if let Some(f) = unary {
            self.check(count == 1 && is_gen_float(&types[0]), name)?;
            return Ok(self.component_map(values, Base::Float, |c, ops, x| {
                c.call_function(ops, Function::One(f), [x[0], x[0]])
            }));
        }
        let word = match name {
            "sqrt" => Some(Word::Sqrt),
            "floor" => Some(Word::Floor),
            "ceil" => Some(Word::Ceil),
            "trunc" if es3 => Some(Word::Trunc),
            _ => None,
        };
        if let Some(word) = word {
            self.check(count == 1 && is_gen_float(&types[0]), name)?;
            return Ok(self.component_map(values, Base::Float, |c, ops, x| c.step(ops, word, x)));
        }
        match name {
            "radians" | "degrees" | "inversesqrt" | "fract" => {
                self.check(count == 1 && is_gen_float(&types[0]), name)?;
                Ok(self.component_map(values, Base::Float, |c, ops, [x, ..]| {
                    let (word, from) = match name {
                        "radians" => (Word::Mul, [x, c.float(1.0_f32.to_radians()), 0]),
                        "degrees" => (Word::Mul, [x, c.float(1.0_f32.to_degrees()), 0]),
                        "inversesqrt" => {
                            let root = c.step(ops, Word::Sqrt, [x, 0, 0]);
                            (Word::Div, [c.float(1.0), root, 0])
                        }
                        _ => (Word::Sub, [x, c.step(ops, Word::Floor, [x, 0, 0]), 0]),
                    };
                    c.step(ops, word, from)
                }))
            }
            "abs" | "sign" => {
                self.check(count == 1, name)?;
                let abs = name == "abs";
                match &types[0] {
                    Ty::Vec(Base::Float, _) => {
                        Ok(self.component_map(values, Base::Float, |c, ops, [x, ..]| {
                            if abs {
                                return c.absolute(ops, x);
                            }
                            let (zero, one, minus) = (c.float(0.0), c.float(1.0), c.float(-1.0));
                            let above = c.step(ops, Word::Less, [zero, x, 0]);
                            let below = c.step(ops, Word::Less, [x, zero, 0]);
                            let up = c.step(ops, Word::And, [above, one, 0]);
                            let down = c.step(ops, Word::And, [below, minus, 0]);
                            c.step(ops, Word::Or, [up, down, 0])
                        }))
                    }
                    Ty::Vec(Base::Int, _) if es3 => {
                        Ok(self.word_map(values, Base::Int, move |x| {
                            let value = x[0] as i32;
                            (if abs {
                                value.wrapping_abs()
                            } else {
                                value.signum()
                            }) as u32
                        }))
                    }
                    _ => self.check(false, name).map(|_| unreachable!()),
                }
            }
            "atan" => {
                self.check(
                    is_gen_float(&types[0]) && (count == 1 || (count == 2 && types[1] == types[0])),
                    name,
                )?;
                Ok(self.component_map(values, Base::Float, |c, ops, x| {
                    if count == 1 {
                        c.call_function(ops, Function::One(f32::atan), [x[0], x[0]])
                    } else {
                        c.call_function(ops, Function::Two(f32::atan2), [x[0], x[1]])
                    }
                }))
            }
            "pow" => {
                self.check(
                    count == 2 && is_gen_float(&types[0]) && types[1] == types[0],
                    name,
                )?;
                Ok(self.component_map(values, Base::Float, |c, ops, x| {
                    c.call_function(ops, Function::Two(f32::powf), [x[0], x[1]])
                }))
            }
            "mod" => {
                self.check(
                    count == 2 && is_gen_float(&types[0]) && same_or_scalar(1),
                    name,
                )?;
                Ok(
                    self.component_map(values, Base::Float, |c, ops, [x, y, _]| {
                        let times = c.step(ops, Word::Div, [x, y, 0]);
                        let whole = c.step(ops, Word::Floor, [times, 0, 0]);
                        let taken = c.step(ops, Word::Mul, [y, whole, 0]);
                        c.step(ops, Word::Sub, [x, taken, 0])
                    }),
                )
            }
            "min" | "max" => {
                self.check(count == 2, name)?;
                let minimum = name == "min";
                match &types[0] {
                    Ty::Vec(Base::Float, _) => {
                        self.check(same_or_scalar(1), name)?;
                        let word = if minimum { Word::Min } else { Word::Max };
                        Ok(self
                            .component_map(values, Base::Float, |c, ops, x| c.step(ops, word, x)))
                    }
                    Ty::Vec(base @ (Base::Int | Base::Uint), _) if es3 => {
                        let base = *base;
                        self.check(types[1] == types[0] || types[1] == Ty::Vec(base, 1), name)?;
                        Ok(self.word_map(values, base, move |x| {
                            let order = if base == Base::Int {
                                (x[0] as i32).cmp(&(x[1] as i32))
                            } else {
                                x[0].cmp(&x[1])
                            };
                            if order.is_lt() == minimum { x[0] } else { x[1] }
                        }))
                    }
                    _ => self.check(false, name).map(|_| unreachable!()),
                }
            }
            "clamp" => {
                self.check(count == 3, name)?;
                match &types[0] {
                    Ty::Vec(Base::Float, _) => {
                        self.check(same_or_scalar(1) && types[2] == types[1], name)?;
                        Ok(self.component_map(values, Base::Float, Compiler::held))
                    }
                    Ty::Vec(base @ (Base::Int | Base::Uint), _) if es3 => {
                        let base = *base;
                        self.check(
                            (types[1] == types[0] || types[1] == Ty::Vec(base, 1))
                                && types[2] == types[1],
                            name,
                        )?;
                        Ok(self.word_map(values, base, move |x| {
                            if base == Base::Int {
                                (x[0] as i32).max(x[1] as i32).min(x[2] as i32) as u32
                            } else {
                                x[0].max(x[1]).min(x[2])
                            }
                        }))
                    }
                    _ => self.check(false, name).map(|_| unreachable!()),
                }
            }
            "mix" => {
                self.check(
                    count == 3 && is_gen_float(&types[0]) && types[1] == types[0],
                    name,
                )?;
                if matches!(types[2], Ty::Vec(Base::Bool, _))
                    && es3
                    && types[2].size() == types[0].size()
                {
                    return Ok(
                        self.component_map(values, Base::Float, |c, ops, [x, y, pick]| {
                            let zero = c.word(0);
                            let first = c.step(ops, Word::IntEqual, [pick, zero, 0]);
                            c.step(ops, Word::Choose, [first, x, y])
                        }),
                    );
                }
                self.check(same_or_scalar(2), name)?;
                Ok(
                    self.component_map(values, Base::Float, |c, ops, [x, y, part]| {
                        let one = c.float(1.0);
                        let rest = c.step(ops, Word::Sub, [one, part, 0]);
                        let first = c.step(ops, Word::Mul, [x, rest, 0]);
                        let second = c.step(ops, Word::Mul, [y, part, 0]);
                        c.step(ops, Word::Add, [first, second, 0])
                    }),
                )
            }
            "step" => {
                self.check(
                    count == 2
                        && is_gen_float(&types[1])
                        && (types[0] == types[1] || types[0] == FLOAT),
                    name,
                )?;
                Ok(
                    self.component_map(values, Base::Float, |c, ops, [edge, x, _]| {
                        let one = c.float(1.0);
                        let below = c.step(ops, Word::Less, [x, edge, 0]);
                        c.step(ops, Word::Without, [below, one, 0])
                    }),
                )
            }
            "smoothstep" => {
                self.check(
                    count == 3
                        && is_gen_float(&types[2])
                        && types[1] == types[0]
                        && (types[0] == types[2] || types[0] == FLOAT),
                    name,
                )?;
                Ok(
                    self.component_map(values, Base::Float, |c, ops, [low, high, x]| {
                        let (zero, one) = (c.float(0.0), c.float(1.0));
                        let along = c.step(ops, Word::Sub, [x, low, 0]);
                        let span = c.step(ops, Word::Sub, [high, low, 0]);
                        let part = c.step(ops, Word::Div, [along, span, 0]);
                        let t = c.held(ops, [part, zero, one]);
                        let (two, three) = (c.float(2.0), c.float(3.0));
                        let twice = c.step(ops, Word::Mul, [two, t, 0]);
                        let rest = c.step(ops, Word::Sub, [three, twice, 0]);
                        let square = c.step(ops, Word::Mul, [t, t, 0]);
                        c.step(ops, Word::Mul, [square, rest, 0])
                    }),
                )
            }
            "length" | "normalize" | "dot" | "distance" | "faceforward" | "reflect" | "refract"
            | "cross" => self.geometric(name, values),
            "matrixCompMult" => {
                self.check(
                    count == 2 && matches!(types[0], Ty::Mat(..)) && types[1] == types[0],
                    name,
                )?;
                let ty = types[0].clone();
                let (mut ops, slots, constant) = parts(values);
                let (a, b) = (slots[0].0, slots[1].0);
                let size = ty.slots();
                let out = self.allocate(size);
                ops.extend(
                    (0..size)
                        .map(|index| Op::Word(Word::Mul, out + index, [a + index, b + index, 0])),
                );
                Ok(Value {
                    ty,
                    slot: out,
                    constant,
                    code: Some(Op::All(ops)),
                })
            }
            "transpose" if es3 => {
                let Some(Ty::Mat(columns, rows)) = types.first().cloned() else {
                    return self.check(false, name).map(|_| unreachable!());
                };
                let (columns, rows) = (usize::from(columns), usize::from(rows));
                Ok(self.vector_function(
                    values,
                    Ty::Mat(rows as u8, columns as u8),
                    move |x, out| {
                        for column in 0..columns {
                            for row in 0..rows {
                                out[row * columns + column] = x[0][column * rows + row];
                            }
                        }
                    },
                ))
            }
            "outerProduct" if es3 => {
                self.check(
                    count == 2 && is_gen_float(&types[0]) && is_gen_float(&types[1]),
                    name,
                )?;
                let (rows, columns) = (usize::from(types[0].size()), usize::from(types[1].size()));
                Ok(self.vector_function(
                    values,
                    Ty::Mat(columns as u8, rows as u8),
                    move |x, out| {
                        for column in 0..columns {
                            for row in 0..rows {
                                out[column * rows + row] = x[0][row] * x[1][column];
                            }
                        }
                    },
                ))
            }
            "determinant" | "inverse" if es3 => {
                let Some(Ty::Mat(size, rows)) = types.first().cloned().filter(|_| count == 1)
                else {
                    return self.check(false, name).map(|_| unreachable!());
                };
                self.check(size == rows, name)?;
                let size = usize::from(size);
                let determinant = name == "determinant";
                let result = if determinant { FLOAT } else { types[0].clone() };
                Ok(self.vector_function(values, result, move |x, out| {
                    let (det, inverse) = invert(x[0], size);
                    if determinant {
                        out[0] = det;
                    } else {
                        out.copy_from_slice(&inverse);
                    }
                }))
            }
            "lessThan" | "lessThanEqual" | "greaterThan" | "greaterThanEqual" | "equal"
            | "notEqual" => {
                self.check(
                    count == 2 && types[0] == types[1] && types[0].size() >= 2,
                    name,
                )?;
                let Some(base) = types[0].base() else {
                    return self.check(false, name).map(|_| unreachable!());
                };
                let ordered = !matches!(name, "equal" | "notEqual");
                self.check(
                    !(ordered && base == Base::Bool) && (es3 || base != Base::Uint),
                    name,
                )?;
                Ok(self.component_map(values, Base::Bool, |c, ops, [x, y, _]| {
                    let one = c.word(1);
                    let (word, mask) = if ordered {
                        let op = match name {
                            "lessThan" => "<",
                            "lessThanEqual" => "<=",
                            "greaterThan" => ">",
                            _ => ">=",
                        };
                        (Word::And, c.compare(ops, op, base, x, y))
                    } else {
                        let same = if base == Base::Float {
                            Word::Equal
                        } else {
                            Word::IntEqual
                        };
                        let mask = c.step(ops, same, [x, y, 0]);
                        let equal = name == "equal";
                        (if equal { Word::And } else { Word::Without }, mask)
                    };
                    c.step(ops, word, [mask, one, 0])
                }))
            }
            "any" | "all" => {
                self.check(
                    count == 1 && matches!(types[0], Ty::Vec(Base::Bool, 2..=4)),
                    name,
                )?;
                // any fails where all of them do, and all where any does
                let word = if name == "any" { Word::And } else { Word::Or };
                let size = usize::from(types[0].size());
                let (mut ops, slots, constant) = parts(values);
                let (zero, one) = (self.word(0), self.word(1));
                let mut fails = self.step(&mut ops, Word::IntEqual, [slots[0].0, zero, 0]);
                for index in 1..size {
                    let slot = slots[0].0 + index;
                    let next = self.step(&mut ops, Word::IntEqual, [slot, zero, 0]);
                    fails = self.step(&mut ops, word, [fails, next, 0]);
                }
                let out = self.step(&mut ops, Word::Without, [fails, one, 0]);
                Ok(Value {
                    ty: BOOL,
                    slot: out,
                    constant,
                    code: Some(Op::All(ops)),
                })
            }
            "not" => {
                self.check(
                    count == 1 && matches!(types[0], Ty::Vec(Base::Bool, 2..=4)),
                    name,
                )?;
                Ok(self.component_map(values, Base::Bool, |c, ops, [x, ..]| {
                    let (zero, one) = (c.word(0), c.word(1));
                    let clear = c.step(ops, Word::IntEqual, [x, zero, 0]);
                    c.step(ops, Word::And, [clear, one, 0])
                }))
            }
            "dFdx" | "dFdy" | "fwidth" | "dFdxEXT" | "dFdyEXT" | "fwidthEXT" => {
                self.check(count == 1 && is_gen_float(&types[0]), name)?;
                if self.stage != Stage::Fragment {
                    return self.fail(format!("'{name}' : only available in fragment shaders"));
                }
                if !es3
                    && !self
                        .extensions
                        .iter()
                        .any(|extension| extension == "GL_OES_standard_derivatives")
                {
                    return self.fail(format!(
                        "'{name}' : requires extension GL_OES_standard_derivatives"
                    ));
                }
                let kind = name.trim_end_matches("EXT");
                let mut value = self.component_map(values, Base::Float, |c, ops, [x, ..]| {
                    // lanes 0 and 1 are the top row of the quad, 2 and 3 the bottom
                    let corner = c.step(ops, Word::Spread(0), [x, 0, 0]);
                    let along = |c: &mut Compiler, ops: &mut Vec<Op>, lane: u8| {
                        let other = c.step(ops, Word::Spread(lane), [x, 0, 0]);
                        c.step(ops, Word::Sub, [other, corner, 0])
                    };
                    match kind {
                        "dFdx" => along(c, ops, 1),
                        "dFdy" => along(c, ops, 2),
                        _ => {
                            let (dx, dy) = (along(c, ops, 1), along(c, ops, 2));
                            let (dx, dy) = (c.absolute(ops, dx), c.absolute(ops, dy));
                            c.step(ops, Word::Add, [dx, dy, 0])
                        }
                    }
                });
                value.constant = false;
                Ok(value)
            }
            "floatBitsToInt" | "floatBitsToUint" if es3 => {
                self.check(count == 1 && is_gen_float(&types[0]), name)?;
                let base = if name == "floatBitsToInt" {
                    Base::Int
                } else {
                    Base::Uint
                };
                Ok(self.component_map(values, base, |_, _, x| x[0]))
            }
            "intBitsToFloat" | "uintBitsToFloat" if es3 => {
                let wanted = if name == "intBitsToFloat" {
                    Base::Int
                } else {
                    Base::Uint
                };
                self.check(
                    count == 1
                        && types[0].base() == Some(wanted)
                        && matches!(types[0], Ty::Vec(..)),
                    name,
                )?;
                Ok(self.component_map(values, Base::Float, |_, _, x| x[0]))
            }
            "isnan" | "isinf" if es3 => {
                self.check(count == 1 && is_gen_float(&types[0]), name)?;
                let nan = name == "isnan";
                Ok(self.component_map(values, Base::Bool, |c, ops, [x, ..]| {
                    let one = c.word(1);
                    if nan {
                        let number = c.step(ops, Word::Equal, [x, x, 0]);
                        return c.step(ops, Word::Without, [number, one, 0]);
                    }
                    let size = c.absolute(ops, x);
                    let endless = c.float(f32::INFINITY);
                    let same = c.step(ops, Word::Equal, [size, endless, 0]);
                    c.step(ops, Word::And, [same, one, 0])
                }))
            }
            "packHalf2x16" | "packSnorm2x16" | "packUnorm2x16" if es3 => {
                self.check(count == 1 && types[0] == Ty::Vec(Base::Float, 2), name)?;
                let pack: fn(f32) -> u32 = match name {
                    "packHalf2x16" => to_half,
                    "packSnorm2x16" => {
                        |value| ((value.clamp(-1.0, 1.0) * 32767.0).round() as i32 as u32) & 0xffff
                    }
                    _ => |value| (value.clamp(0.0, 1.0) * 65535.0).round() as u32,
                };
                let (codes, slots, constant) = parts(values);
                let source = slots[0].0;
                let out = self.allocate(1);
                Ok(Value {
                    ty: UINT,
                    slot: out,
                    constant,
                    code: work(
                        codes,
                        Self::host(reads(&slots), vec![(out, 1)], move |m| {
                            for lane in 0..LANES {
                                let word = pack(m.float(source, lane))
                                    | (pack(m.float(source + 1, lane)) << 16);
                                m.set(out, lane, word);
                            }
                        }),
                    ),
                })
            }
            "unpackHalf2x16" | "unpackSnorm2x16" | "unpackUnorm2x16" if es3 => {
                self.check(count == 1 && types[0] == UINT, name)?;
                let unpack: fn(u32) -> f32 = match name {
                    "unpackHalf2x16" => from_half,
                    "unpackSnorm2x16" => {
                        |half| (f32::from(half as u16 as i16) / 32767.0).clamp(-1.0, 1.0)
                    }
                    _ => |half| half as f32 / 65535.0,
                };
                let (codes, slots, constant) = parts(values);
                let source = slots[0].0;
                let out = self.allocate(2);
                Ok(Value {
                    ty: Ty::Vec(Base::Float, 2),
                    slot: out,
                    constant,
                    code: work(
                        codes,
                        Self::host(reads(&slots), vec![(out, 2)], move |m| {
                            for lane in 0..LANES {
                                let word = m.get(source, lane);
                                for (index, half) in
                                    [word & 0xffff, word >> 16].into_iter().enumerate()
                                {
                                    m.set_float(out + index, lane, unpack(half));
                                }
                            }
                        }),
                    ),
                })
            }
            _ => self.texture_function(name, values),
        }
    }

    // the fraction of x, with its whole part stored in the second argument
    pub(super) fn modf(&mut self, mut values: Vec<Value>, whole: super::Place) -> Result<Value> {
        self.check(
            values.len() == 2 && is_gen_float(&values[0].ty) && values[1].ty == values[0].ty,
            "modf",
        )?;
        let size = values[0].ty.slots();
        let kept = self.allocate(size);
        let store = Self::store(whole, kept);
        let mut ops: Vec<Op> = values
            .pop()
            .and_then(|value| value.code)
            .into_iter()
            .collect();
        let source = values[0].slot;
        let mut fraction = self.component_map(values, Base::Float, |c, ops, [x, ..]| {
            let whole = c.step(ops, Word::Trunc, [x, 0, 0]);
            c.step(ops, Word::Sub, [x, whole, 0])
        });
        ops.extend(fraction.code.take());
        ops.extend(
            (0..size).map(|index| Op::Word(Word::Trunc, kept + index, [source + index, 0, 0])),
        );
        ops.push(store);
        fraction.constant = false;
        fraction.code = Some(Op::All(ops));
        Ok(fraction)
    }

    fn geometric(&mut self, name: &str, values: Vec<Value>) -> Result<Value> {
        let types: Vec<Ty> = values.iter().map(|value| value.ty.clone()).collect();
        let all_same = types.iter().all(|ty| *ty == types[0]) && is_gen_float(&types[0]);
        let size = usize::from(types.first().map_or(0, Ty::size));
        let ty = types.first().cloned().unwrap_or(FLOAT);
        let known = match (name, values.len()) {
            ("length" | "normalize", 1) | ("dot" | "distance" | "reflect", 2) => all_same,
            ("cross", 2) => all_same && size == 3,
            ("faceforward", 3) => all_same,
            ("refract", 3) => types[0] == types[1] && is_gen_float(&types[0]) && types[2] == FLOAT,
            _ => false,
        };
        self.check(known, name)?;
        let (mut list, slots, constant) = parts(values);
        let ops = &mut list;
        let slot = |argument: usize, index: usize| slots[argument].0 + index;
        let out = self.allocate(size);
        // the sum of the products of two arguments' components
        let dot = |c: &mut Compiler, ops: &mut Vec<Op>, a: usize, b: usize| {
            let sum = c.allocate(1);
            c.products(
                ops,
                (0..size).map(|index| (slot(a, index), slot(b, index))),
                sum,
            );
            sum
        };
        let mut result = ty;
        match name {
            "dot" => {
                let sum = dot(self, ops, 0, 1);
                ops.push(copy(sum, out));
                result = FLOAT;
            }
            "length" => {
                let sum = dot(self, ops, 0, 0);
                ops.push(Op::Word(Word::Sqrt, out, [sum, 0, 0]));
                result = FLOAT;
            }
            "distance" => {
                let apart: Vec<usize> = (0..size)
                    .map(|index| self.step(ops, Word::Sub, [slot(0, index), slot(1, index), 0]))
                    .collect();
                let sum = self.allocate(1);
                self.products(ops, apart.iter().map(|&at| (at, at)), sum);
                ops.push(Op::Word(Word::Sqrt, out, [sum, 0, 0]));
                result = FLOAT;
            }
            "normalize" => {
                let sum = dot(self, ops, 0, 0);
                let length = self.step(ops, Word::Sqrt, [sum, 0, 0]);
                ops.extend(
                    (0..size)
                        .map(|index| Op::Word(Word::Div, out + index, [slot(0, index), length, 0])),
                );
            }
            "cross" => {
                for index in 0..3 {
                    let (next, last) = ((index + 1) % 3, (index + 2) % 3);
                    let first = self.step(ops, Word::Mul, [slot(0, next), slot(1, last), 0]);
                    let second = self.step(ops, Word::Mul, [slot(1, next), slot(0, last), 0]);
                    ops.push(Op::Word(Word::Sub, out + index, [first, second, 0]));
                }
            }
            "faceforward" => {
                let facing = dot(self, ops, 2, 1);
                let (zero, sign) = (self.float(0.0), self.word(1 << 31));
                let toward = self.step(ops, Word::Less, [facing, zero, 0]);
                let flip = self.step(ops, Word::Without, [toward, sign, 0]);
                ops.extend(
                    (0..size)
                        .map(|index| Op::Word(Word::Xor, out + index, [slot(0, index), flip, 0])),
                );
            }
            "reflect" => {
                let along = dot(self, ops, 1, 0);
                let two = self.float(2.0);
                let twice = self.step(ops, Word::Mul, [two, along, 0]);
                for index in 0..size {
                    let back = self.step(ops, Word::Mul, [twice, slot(1, index), 0]);
                    ops.push(Op::Word(Word::Sub, out + index, [slot(0, index), back, 0]));
                }
            }
            _ => {
                let eta = slot(2, 0);
                let along = dot(self, ops, 1, 0);
                let (zero, one) = (self.float(0.0), self.float(1.0));
                let square = self.step(ops, Word::Mul, [along, along, 0]);
                let rest = self.step(ops, Word::Sub, [one, square, 0]);
                let eta_squared = self.step(ops, Word::Mul, [eta, eta, 0]);
                let bent = self.step(ops, Word::Mul, [eta_squared, rest, 0]);
                let k = self.step(ops, Word::Sub, [one, bent, 0]);
                let inside = self.step(ops, Word::Less, [k, zero, 0]);
                let root = self.step(ops, Word::Sqrt, [k, 0, 0]);
                let scaled = self.step(ops, Word::Mul, [eta, along, 0]);
                let across = self.step(ops, Word::Add, [scaled, root, 0]);
                for index in 0..size {
                    let first = self.step(ops, Word::Mul, [eta, slot(0, index), 0]);
                    let second = self.step(ops, Word::Mul, [across, slot(1, index), 0]);
                    let sent = self.step(ops, Word::Sub, [first, second, 0]);
                    ops.push(Op::Word(Word::Without, out + index, [inside, sent, 0]));
                }
            }
        }
        Ok(Value {
            ty: result,
            slot: out,
            constant,
            code: Some(Op::All(list)),
        })
    }

    // texture lookups, the GLSL ES 1.00 names and the 3.00 overloads alike
    fn texture_function(&mut self, name: &str, values: Vec<Value>) -> Result<Value> {
        let types: Vec<Ty> = values.iter().map(|value| value.ty.clone()).collect();
        let Some(Ty::Sampler(kind, base)) = types.first().cloned() else {
            return self.fail(format!("'{name}' : no matching overloaded function found"));
        };
        let es3 = self.version >= 300;
        let lod_extension = self
            .extensions
            .iter()
            .any(|extension| extension == "GL_EXT_shader_texture_lod");
        let name_base = name.trim_end_matches("EXT");
        let coordinates = match kind {
            SamplerKind::Two => 2,
            SamplerKind::Cube
            | SamplerKind::Three
            | SamplerKind::TwoArray
            | SamplerKind::TwoShadow => 3,
            SamplerKind::CubeShadow | SamplerKind::TwoArrayShadow => 4,
        };
        let result = match kind {
            SamplerKind::TwoShadow | SamplerKind::CubeShadow | SamplerKind::TwoArrayShadow => FLOAT,
            _ => Ty::Vec(base, 4),
        };
        let fail = |compiler: &Compiler| {
            compiler.fail::<Value>(format!("'{name}' : no matching overloaded function found"))
        };
        let float_vec = |ty: &Ty, size: u8| *ty == Ty::Vec(Base::Float, size);
        // (projective divisor component, lod mode)
        enum Mode {
            Implicit,
            Bias,
            Lod,
            Grad,
        }
        let (projective, mode): (Option<usize>, Mode) = match name_base {
            "texture2D" | "textureCube" if !es3 => {
                let expected = if name_base == "texture2D" { 2 } else { 3 };
                if coordinates != expected || !float_vec(&types[1], expected as u8) {
                    return fail(self);
                }
                (
                    None,
                    if values.len() == 3 {
                        Mode::Bias
                    } else {
                        Mode::Implicit
                    },
                )
            }
            "texture2DProj" if !es3 => {
                let size = types.get(1).map_or(0, Ty::size);
                if kind != SamplerKind::Two || !(size == 3 || size == 4) {
                    return fail(self);
                }
                (
                    Some(usize::from(size) - 1),
                    if values.len() == 3 {
                        Mode::Bias
                    } else {
                        Mode::Implicit
                    },
                )
            }
            "texture2DLod" | "textureCubeLod" | "texture2DProjLod" if !es3 => {
                if self.stage == Stage::Fragment && !lod_extension {
                    return self.fail(format!("'{name}' : only available in vertex shaders"));
                }
                let projective = name_base == "texture2DProjLod";
                (
                    if projective {
                        Some(usize::from(types[1].size()) - 1)
                    } else {
                        None
                    },
                    Mode::Lod,
                )
            }
            "texture2DGrad" | "textureCubeGrad" if !es3 && lod_extension => (None, Mode::Grad),
            "texture" if es3 => {
                if !float_vec(&types[1], coordinates as u8) {
                    return fail(self);
                }
                (
                    None,
                    if values.len() == 3 {
                        Mode::Bias
                    } else {
                        Mode::Implicit
                    },
                )
            }
            "textureProj" if es3 => (
                Some(usize::from(types[1].size()) - 1),
                if values.len() == 3 {
                    Mode::Bias
                } else {
                    Mode::Implicit
                },
            ),
            "textureLod" if es3 => (None, Mode::Lod),
            "textureProjLod" if es3 => (Some(usize::from(types[1].size()) - 1), Mode::Lod),
            "textureGrad" if es3 => (None, Mode::Grad),
            "texelFetch" if es3 => return self.texel_fetch(kind, base, values),
            "textureSize" if es3 => return self.texture_size(kind, values),
            _ => return fail(self),
        };
        let (codes, slots, _) = parts(values);
        let sampler = slots[0].0;
        let (coords, coord_count) = (slots[1].0, slots[1].1.slots());
        let extra: Vec<usize> = slots[2..].iter().map(|(slot, _)| *slot).collect();
        let extra_sizes: Vec<usize> = slots[2..].iter().map(|(_, ty)| ty.slots()).collect();
        let stage_is_vertex = self.stage == Stage::Vertex;
        let count = result.slots();
        let out = self.allocate(count);
        let scalar = count == 1;
        Ok(Value {
            ty: result,
            slot: out,
            constant: false,
            code: work(
                codes,
                Self::host(reads(&slots), vec![(out, count)], move |m| {
                    let unit = m.get(sampler, 0);
                    let mut lanes = [[0.0_f32; 4]; LANES];
                    for (lane, coordinate) in lanes.iter_mut().enumerate() {
                        for (index, value) in
                            coordinate.iter_mut().enumerate().take(coord_count.min(4))
                        {
                            *value = m.float(coords + index, lane);
                        }
                        if let Some(divisor) = projective {
                            let w = coordinate[divisor];
                            for value in coordinate.iter_mut().take(divisor) {
                                *value /= w;
                            }
                            if divisor == 3 {
                                coordinate[2] = 0.0;
                            }
                        }
                    }
                    let lod = match mode {
                        Mode::Implicit if stage_is_vertex => Lod::Explicit([0.0; LANES]),
                        Mode::Implicit => Lod::Implicit(0.0),
                        Mode::Bias if stage_is_vertex => Lod::Explicit([0.0; LANES]),
                        Mode::Bias => Lod::Implicit(m.float(extra[0], 0)),
                        Mode::Lod => {
                            Lod::Explicit(std::array::from_fn(|lane| m.float(extra[0], lane)))
                        }
                        Mode::Grad => {
                            let size = extra_sizes[0].min(3);
                            let read = |slot: usize, lane: usize, m: &Machine| -> [f32; 3] {
                                let mut value = [0.0; 3];
                                for (index, item) in value.iter_mut().enumerate().take(size) {
                                    *item = m.float(slot + index, lane);
                                }
                                value
                            };
                            Lod::Gradient(
                                std::array::from_fn(|lane| read(extra[0], lane, m)),
                                std::array::from_fn(|lane| read(extra[1], lane, m)),
                            )
                        }
                    };
                    let mut texels = [[0.0_f32; 4]; LANES];
                    m.textures.sample(unit, kind, &lanes, lod, &mut texels);
                    for (lane, texel) in texels.iter().enumerate() {
                        if scalar {
                            m.set_float(out, lane, texel[0]);
                            continue;
                        }
                        for (index, value) in texel.iter().enumerate() {
                            let word = match base {
                                Base::Float => of_f32(*value),
                                Base::Int => (*value as i32) as u32,
                                _ => *value as u32,
                            };
                            m.set(out + index, lane, word);
                        }
                    }
                }),
            ),
        })
    }

    fn texel_fetch(&mut self, kind: SamplerKind, base: Base, values: Vec<Value>) -> Result<Value> {
        let coordinates = if kind == SamplerKind::Two { 2 } else { 3 };
        if values.len() != 3
            || values[1].ty != Ty::Vec(Base::Int, coordinates)
            || values[2].ty != INT
        {
            return self.fail("'texelFetch' : no matching overloaded function found");
        }
        let (codes, slots, _) = parts(values);
        let (sampler, coords, level) = (slots[0].0, slots[1].0, slots[2].0);
        let out = self.allocate(4);
        let count = usize::from(coordinates);
        Ok(Value {
            ty: Ty::Vec(base, 4),
            slot: out,
            constant: false,
            code: work(
                codes,
                Self::host(reads(&slots), vec![(out, 4)], move |m| {
                    let unit = m.get(sampler, 0);
                    for lane in 0..LANES {
                        let mut at = [0_i32; 4];
                        for (index, item) in at.iter_mut().enumerate().take(count) {
                            *item = m.get(coords + index, lane) as i32;
                        }
                        let texel = m.textures.fetch(unit, kind, at, m.get(level, lane) as i32);
                        for (index, value) in texel.iter().enumerate() {
                            let word = match base {
                                Base::Float => of_f32(*value),
                                Base::Int => (*value as i32) as u32,
                                _ => *value as u32,
                            };
                            m.set(out + index, lane, word);
                        }
                    }
                }),
            ),
        })
    }

    fn texture_size(&mut self, kind: SamplerKind, values: Vec<Value>) -> Result<Value> {
        let size: u8 = match kind {
            SamplerKind::Two
            | SamplerKind::TwoShadow
            | SamplerKind::Cube
            | SamplerKind::CubeShadow => 2,
            _ => 3,
        };
        if values.len() != 2 || values[1].ty != INT {
            return self.fail("'textureSize' : no matching overloaded function found");
        }
        let (codes, slots, _) = parts(values);
        let (sampler, level) = (slots[0].0, slots[1].0);
        let out = self.allocate(usize::from(size));
        Ok(Value {
            ty: Ty::Vec(Base::Int, size),
            slot: out,
            constant: false,
            code: work(
                codes,
                Self::host(reads(&slots), vec![(out, usize::from(size))], move |m| {
                    let unit = m.get(sampler, 0);
                    for lane in 0..LANES {
                        let dimensions = m.textures.size(unit, kind, m.get(level, lane) as i32);
                        for (index, value) in dimensions.iter().enumerate().take(usize::from(size))
                        {
                            m.set(out + index, lane, *value as u32);
                        }
                    }
                }),
            ),
        })
    }
}

// the determinant and inverse of a square column-major matrix
fn invert(matrix: &[f32], size: usize) -> (f32, Vec<f32>) {
    let at = |column: usize, row: usize| matrix[column * size + row];
    let mut augmented: Vec<Vec<f64>> = (0..size)
        .map(|row| {
            let mut line: Vec<f64> = (0..size).map(|column| f64::from(at(column, row))).collect();
            line.extend((0..size).map(|column| if column == row { 1.0 } else { 0.0 }));
            line
        })
        .collect();
    let mut determinant = 1.0_f64;
    for column in 0..size {
        let pivot = (column..size)
            .max_by(|a, b| {
                augmented[*a][column]
                    .abs()
                    .total_cmp(&augmented[*b][column].abs())
            })
            .unwrap_or(column);
        if augmented[pivot][column] == 0.0 {
            return (0.0, vec![f32::NAN; size * size]);
        }
        if pivot != column {
            augmented.swap(pivot, column);
            determinant = -determinant;
        }
        let value = augmented[column][column];
        determinant *= value;
        for item in augmented[column].iter_mut() {
            *item /= value;
        }
        for row in 0..size {
            if row != column {
                let factor = augmented[row][column];
                if factor != 0.0 {
                    let pivot = augmented[column].clone();
                    for (target, source) in augmented[row].iter_mut().zip(&pivot) {
                        *target -= factor * source;
                    }
                }
            }
        }
    }
    let mut inverse = vec![0.0; size * size];
    for column in 0..size {
        for row in 0..size {
            inverse[column * size + row] = augmented[row][size + column] as f32;
        }
    }
    (determinant as f32, inverse)
}
