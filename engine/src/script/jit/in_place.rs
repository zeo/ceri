// steps compiled code has no machine code for, done straight on the stack it is using. leaving
// compiled code instead would write out a frame for every function on the stack, so this takes
// the cases that run no script and throw nothing, and leaves the rest untouched.

use super::super::ast::BinaryOperator;
use super::super::operations::{GetOutcome, VmIterator, is_primitive};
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

// a date where arithmetic on it reads its time, as nothing replaced how dates convert
fn plain_date(heap: &Heap, value: &Value) -> Option<f64> {
    use super::super::dates::DateMethod;
    let Value::Object(object) = value else {
        return None;
    };
    let ObjectClass::Date(time) = unsafe { heap.object_ref(object) }?.class else {
        return None;
    };
    let is_native = |key: &str, wanted: DateMethod| {
        let wanted = std::mem::discriminant(&wanted);
        matches!(
            plain_get(heap, object, key),
            Some(Value::Object(method)) if unsafe { heap.object_ref(&method) }.is_some_and(|method| {
                matches!(&method.class, ObjectClass::Native(native)
                    if matches!(&**native, Native::Date(found) if std::mem::discriminant(found) == wanted))
            })
        )
    };
    (is_native(symbol_key!(toPrimitive), DateMethod::ToPrimitive)
        && is_native("valueOf", DateMethod::GetTime))
    .then_some(time)
}

// the text of a primitive used as a property key
fn plain_key(value: &Value) -> Option<JsStr> {
    match value {
        Value::String(key) | Value::Symbol(key) => Some(key.clone()),
        Value::Undefined | Value::Null | Value::Bool(_) | Value::Number(_) => {
            Some(value.property_key().into())
        }
        _ => None,
    }
}

fn plain_index(rt: &mut ScriptRuntime, heap: &Heap, object: &Value, key: &Value) -> Option<Value> {
    match object {
        Value::Object(handle) => {
            let class = &unsafe { heap.object_ref(handle) }?.class;
            if matches!(class, ObjectClass::Arguments(Some(_))) && matches!(key, Value::Number(_)) {
                // a mapped argument is read from the parameter it names
                let own = unsafe { heap.object_ref(handle) }?.slot_ref(&plain_key(key)?)?;
                own.value()?;
                return match rt.get_index_tail(object, key.clone()) {
                    Ok(GetOutcome::Value(value)) => Some(value),
                    _ => None,
                };
            }
            plain_get(heap, handle, &plain_key(key)?)
        }
        Value::NodeList(list) => {
            let Value::Number(number) = key else {
                return None;
            };
            let index = *number as usize;
            (index as f64 == *number)
                .then(|| rt.list_nodes(list).get(index).cloned())
                .flatten()
                .map(Value::Element)
        }
        Value::Number(_) if matches!(key, Value::Symbol(_)) => {
            let prototype = rt.intrinsics.number_prototype.clone();
            plain_get(heap, &prototype, &plain_key(key)?)
        }
        _ => None,
    }
}

fn plain_has(rt: &ScriptRuntime, heap: &Heap, key: &Value, object: &Value) -> Option<bool> {
    match (key, object) {
        (_, Value::Object(object)) => Some(
            match unsafe { heap.object_ref(object) }?
                .own_data_or_getter_or_missing(heap, &plain_key(key)?)?
            {
                IcGetHit::Missing => false,
                IcGetHit::Value(value) | IcGetHit::Getter(value) => {
                    value.fast_drop();
                    true
                }
            },
        ),
        (Value::Number(number), Value::Array(array)) if *number >= 0.0 && number.fract() == 0.0 => {
            let array = unsafe { heap.array_ref(array) }?;
            match array.values.get(*number as usize) {
                Some(value) if !matches!(value, Value::Uninitialized) => Some(true),
                _ => (array.is_plain_in(rt.active_realm) && rt.array_protos_clean(heap))
                    .then_some(false),
            }
        }
        _ => None,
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
    let checker = plain_get(heap, function, symbol_key!(hasInstance))?;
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
        B::In => return plain_has(rt, heap, left, right).map(Value::Bool),
        _ => {}
    }
    if matches!(left, Value::Uninitialized) || matches!(right, Value::Uninitialized) {
        return None;
    }
    let both_objects = !is_primitive(left) && !is_primitive(right);
    if simple(left) && simple(right)
        || matches!(operator, B::Equal | B::NotEqual)
            && (both_objects || nullish(left) || nullish(right))
    {
        // operands like these convert without running script
        return rt.binary(operator, left.clone(), right.clone()).ok();
    }
    if matches!(operator, B::Add | B::Equal | B::NotEqual) {
        return None;
    }
    let number = |value: &Value| match value {
        Value::Number(number) => Some(*number),
        _ => plain_date(heap, value),
    };
    let (left, right) = (Value::Number(number(left)?), Value::Number(number(right)?));
    rt.binary(operator, left, right).ok()
}

// what a unary step makes of its operand, None when converting it could run script or throw
fn plain_unary(rt: &mut ScriptRuntime, heap: &Heap, op: Op, value: &Value) -> Option<Value> {
    let number = match value {
        Value::Undefined | Value::Null | Value::Bool(_) | Value::Number(_) | Value::String(_) => {
            rt.coerce_number(value.clone()).ok()?
        }
        _ => plain_date(heap, value)?,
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
            Op::RotateDown3 => std::slice::from_raw_parts_mut(sp.sub(3), 3).rotate_right(1),
            Op::RotateDown4 => std::slice::from_raw_parts_mut(sp.sub(4), 4).rotate_right(1),
            Op::UninitRegs { index, count } => {
                for i in 0..count as usize {
                    let slot = regs.add(index as usize + i);
                    drop_slot_fast(slot);
                    std::ptr::write(slot, Value::Uninitialized);
                }
            }
            op @ (Op::Plus | Op::Negate | Op::ToNumeric) => {
                let Some(value) = plain_unary(rt, heap, op, &*sp.sub(1)) else {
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
            Op::GetIndex => {
                let Some(value) = plain_index(rt, heap, &*sp.sub(2), &*sp.sub(1)) else {
                    return false;
                };
                replace(ctx, 2, value);
            }
            Op::GetRegIndex { array, index } => {
                let (object, key) = (&*regs.add(array as usize), &*regs.add(index as usize));
                let Some(value) = plain_index(rt, heap, object, key) else {
                    return false;
                };
                push(ctx, value);
            }
            op @ (Op::SetIndex | Op::SetIndexPop) => {
                let Value::Object(object) = (*sp.sub(3)).clone() else {
                    return false;
                };
                let (Some(key), Some(target)) = (plain_key(&*sp.sub(2)), heap.object_mut(&object))
                else {
                    return false;
                };
                let stored = target.set_own_plain_data_or_add(
                    &object,
                    heap,
                    &rt.intrinsics.object_prototype,
                    rt.intrinsics.object_proto_shape,
                    &key,
                    (*sp.sub(1)).clone(),
                );
                if stored.is_err() {
                    return false;
                }
                if matches!(op, Op::SetIndex) {
                    let value = (*sp.sub(1)).clone();
                    replace(ctx, 3, value);
                } else {
                    replace(ctx, 3, Value::Undefined);
                    ctx.sp = sp.sub(3);
                }
            }
            Op::ObjectSpread => {
                match (&*sp.sub(2), &*sp.sub(1)) {
                    (_, Value::Undefined | Value::Null) => {}
                    (Value::Object(target), Value::Object(source))
                        if !ObjectHandle::ptr_eq(target, source) =>
                    {
                        let (Some(source), Some(target)) =
                            (heap.object_ref(source), heap.object_mut(target))
                        else {
                            return false;
                        };
                        if !target.spread_plain(heap, source) {
                            return false;
                        }
                    }
                    _ => return false,
                }
                drop_slot_fast(sp.sub(1));
                ctx.sp = sp.sub(1);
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
            Op::SetPrivate => {
                let (Value::Object(holder), Value::String(key) | Value::Symbol(key)) =
                    (&*sp.sub(3), &*sp.sub(2))
                else {
                    return false;
                };
                let Some(target) = heap.object_mut(holder) else {
                    return false;
                };
                if !target.contains_key(key) {
                    return false;
                }
                let value = (*sp.sub(1)).clone();
                let stored = target.set_own_plain_data_or_add(
                    holder,
                    heap,
                    &rt.intrinsics.object_prototype,
                    rt.intrinsics.object_proto_shape,
                    key,
                    value.clone(),
                );
                if stored.is_err() {
                    return false;
                }
                replace(ctx, 3, value);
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
