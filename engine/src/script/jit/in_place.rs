// steps compiled code has no machine code for, done straight on the stack it is using. leaving
// compiled code instead would write out a frame for every function on the stack, so this takes
// the cases that run no script and throw nothing, and leaves the rest untouched.

use super::super::ast::BinaryOperator;
use super::super::operations::{VmIterator, is_primitive};
use super::*;

// the code of the function running now, whose frame may not be written out yet
unsafe fn running_code<'a>(ctx: &JitCtx, heap: &'a Heap) -> Option<&'a Code> {
    unsafe {
        if ctx.fast_depth == 0 {
            let rt = &*ctx.rt;
            let frame = rt.frames.get_unchecked(ctx.top);
            return Some(&*Rc::as_ptr(&frame.code));
        }
        let frame = &*ctx.fast_frames.add(ctx.fast_depth as usize - 1);
        running_closure_of(heap, &*frame.callee_regs.sub(1)).map(|closure| &*closure.code)
    }
}

fn running_closure_of<'a>(heap: &'a Heap, callee: &Value) -> Option<&'a Closure> {
    let Value::Object(handle) = callee else {
        return None;
    };
    // safety: a running function outlives the step it is taking
    match &unsafe { heap.object_ref(handle) }?.class {
        ObjectClass::Function(closure) => Some(closure),
        ObjectClass::Bound(bound) => running_closure_of(heap, &bound.target),
        _ => None,
    }
}

unsafe fn home_object(ctx: &JitCtx, heap: &Heap) -> Option<Value> {
    unsafe {
        let closure = if ctx.fast_depth == 0 {
            let rt = &*ctx.rt;
            rt.frames.get_unchecked(ctx.top).closure.as_deref()?
        } else {
            let frame = &*ctx.fast_frames.add(ctx.fast_depth as usize - 1);
            running_closure_of(heap, &*frame.callee_regs.sub(1))?
        };
        closure.home().map(Value::Object)
    }
}

// an own or inherited data property, None when reading it could run script
fn plain_get(heap: &Heap, object: &ObjectHandle, key: &str) -> Option<Value> {
    // safety: the borrow ends before anything else touches the object
    match unsafe { heap.object_ref(object) }?.own_data_or_getter_or_missing(heap, key)? {
        IcGetHit::Value(value) => Some(value),
        IcGetHit::Missing => Some(Value::Undefined),
        IcGetHit::Getter(getter) => {
            getter.fast_drop();
            None
        }
    }
}

fn plain_instance_of(
    rt: &ScriptRuntime,
    heap: &Heap,
    value: &Value,
    constructor: &Value,
) -> Option<bool> {
    let Value::Object(function) = constructor else {
        return None;
    };
    let is_plain = |object: &ObjectHandle| {
        // safety: the borrow ends before anything else touches the object
        unsafe { heap.object_ref(object) }
            .is_some_and(|object| (object.jit_flags & JIT_FLAG_NO_PROTO_IC) == 0)
    };
    if !matches!(
        unsafe { heap.object_ref(function) }?.class,
        ObjectClass::Function(_) | ObjectClass::Native(_)
    ) {
        return None;
    }
    let checker = plain_get(heap, function, "@@hasInstance")?;
    if !rt.is_default_has_instance(&checker) {
        return None;
    }
    let Value::Object(wanted) = plain_get(heap, function, "prototype")? else {
        return None;
    };
    if is_primitive(value) {
        return Some(false);
    }
    if matches!(value, Value::Object(object) if !is_plain(object)) || !is_plain(&wanted) {
        return None;
    }
    let mut next = rt.prototype_of(value);
    while let Some(prototype) = next {
        if ObjectHandle::ptr_eq(&prototype, &wanted) {
            return Some(true);
        }
        if !is_plain(&prototype) {
            return None;
        }
        next = rt.prototype_of(&Value::Object(prototype));
    }
    Some(false)
}

fn plain_binary(
    rt: &mut ScriptRuntime,
    heap: &Heap,
    operator: BinaryOperator,
    left: &Value,
    right: &Value,
) -> Option<Value> {
    use BinaryOperator as B;
    let same = || super::super::operations::strict_equals(left, right);
    let nullish = |value: &Value| matches!(value, Value::Undefined | Value::Null);
    let simple = |value: &Value| match value {
        Value::String(text) => text.len() < MAX_JOINED_STRING_BYTES / 4,
        _ => value.is_copy() && is_primitive(value),
    };
    match operator {
        B::StrictEqual => return Some(Value::Bool(same())),
        B::StrictNotEqual => return Some(Value::Bool(!same())),
        B::InstanceOf => return plain_instance_of(rt, heap, left, right).map(Value::Bool),
        B::In => return None,
        _ => {}
    }
    if matches!(left, Value::Uninitialized) || matches!(right, Value::Uninitialized) {
        return None;
    }
    let both_objects = matches!((left, right), (Value::Object(_), Value::Object(_)));
    if simple(left) && simple(right)
        || matches!(operator, B::Equal | B::NotEqual)
            && (both_objects || nullish(left) || nullish(right))
    {
        // operands like these convert without running script
        return rt.binary(operator, left.clone(), right.clone()).ok();
    }
    None
}

// what a unary step makes of its operand, None when converting it could run script or throw
fn plain_unary(rt: &mut ScriptRuntime, op: Op, value: &Value) -> Option<Value> {
    let number = match value {
        Value::Undefined | Value::Null | Value::Bool(_) | Value::Number(_) | Value::String(_) => {
            rt.coerce_number(value.clone()).ok()?
        }
        _ => return None,
    };
    Some(Value::Number(if matches!(op, Op::Negate) {
        -number
    } else {
        number
    }))
}

// the object private names of a value live on
fn private_holder(value: &Value) -> Option<&ObjectHandle> {
    match value {
        Value::Object(handle) => Some(handle),
        Value::Element(element) => Some(&element.object),
        _ => None,
    }
}

// takes the step and reports whether it did
pub(super) unsafe fn step_in_place(ctx: &mut JitCtx, op_pc: usize) -> bool {
    unsafe {
        let rt = &mut *ctx.rt;
        let heap = &*ctx.heap;
        let Some(code) = running_code(ctx, heap) else {
            return false;
        };
        let regs = if ctx.fast_depth == 0 {
            ctx.stack_ptr.add(ctx.reg_base)
        } else {
            (*ctx.fast_frames.add(ctx.fast_depth as usize - 1)).callee_regs
        };
        let sp = ctx.sp;
        let push = |ctx: &mut JitCtx, value: Value| {
            std::ptr::write(sp, value);
            ctx.sp = sp.add(1);
        };
        // puts one value where the top `taken` values were
        let replace = |ctx: &mut JitCtx, taken: usize, value: Value| {
            for i in 1..=taken {
                drop_slot_fast(sp.sub(i));
            }
            std::ptr::write(sp.sub(taken), value);
            ctx.sp = sp.sub(taken).add(1);
        };
        match *code.ops.get_unchecked(op_pc) {
            Op::RotateDown4 => std::slice::from_raw_parts_mut(sp.sub(4), 4).rotate_right(1),
            Op::UninitRegs { index, count } => {
                for i in 0..count as usize {
                    let slot = regs.add(index as usize + i);
                    drop_slot_fast(slot);
                    std::ptr::write(slot, Value::Uninitialized);
                }
            }
            op @ (Op::Plus | Op::Negate | Op::ToNumeric) => {
                let Some(value) = plain_unary(rt, op, &*sp.sub(1)) else {
                    return false;
                };
                replace(ctx, 1, value);
            }
            Op::Binary(operator) => {
                let Some(value) = plain_binary(rt, heap, operator, &*sp.sub(2), &*sp.sub(1)) else {
                    return false;
                };
                replace(ctx, 2, value);
            }
            Op::BinaryRegs { left, right, op } => {
                let (left, right) = (&*regs.add(left as usize), &*regs.add(right as usize));
                if matches!(left, Value::Uninitialized) || matches!(right, Value::Uninitialized) {
                    return false;
                }
                let Some(value) = plain_binary(rt, heap, op, left, right) else {
                    return false;
                };
                push(ctx, value);
            }
            Op::Home => {
                let home = home_object(ctx, heap).unwrap_or(Value::Undefined);
                push(ctx, home);
            }
            Op::SuperBase => {
                let Value::Object(home) = &*sp.sub(1) else {
                    return false;
                };
                let Some(object) = heap.object_ref(home) else {
                    return false;
                };
                let base = object.prototype_or(&rt.intrinsics);
                replace(ctx, 1, base.map_or(Value::Null, Value::Object));
            }
            Op::GetSuper(name) => {
                let Value::Object(base) = &*sp.sub(1) else {
                    return false;
                };
                let Some(value) = plain_get(heap, base, &code.names[name as usize]) else {
                    return false;
                };
                replace(ctx, 1, value);
            }
            Op::GetPrivate => {
                let (Some(holder), Value::String(key) | Value::Symbol(key)) =
                    (private_holder(&*sp.sub(2)), &*sp.sub(1))
                else {
                    return false;
                };
                let Some(super::super::object::Slot::Data(value)) =
                    heap.object_ref(holder).and_then(|o| o.slot_ref(key))
                else {
                    return false;
                };
                let value = value.clone();
                replace(ctx, 2, value);
            }
            Op::IterStep(_) => {
                let Value::VmIterator(state) = &*sp.sub(1) else {
                    return false;
                };
                let Ok(mut state) = state.try_borrow_mut() else {
                    return false;
                };
                let next = match &mut *state {
                    VmIterator::Array { array, index } => heap
                        .array_ref(array)
                        .and_then(|array| array.values.get(*index))
                        .map(|value| (index, value.clone().filled())),
                    VmIterator::List { values, index } => {
                        values.get(*index).cloned().map(|value| (index, value))
                    }
                    _ => None,
                };
                let Some((index, value)) = next else {
                    return false;
                };
                *index += 1;
                push(ctx, value);
            }
            _ => return false,
        }
        true
    }
}
