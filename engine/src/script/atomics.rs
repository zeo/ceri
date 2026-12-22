// Atomics over integer typed arrays, in the spec's order of checks: on a SharedArrayBuffer the
// operations are sequentially consistent against every thread that holds the buffer; an
// unshared buffer belongs to one agent, so there they are plain reads and writes

use super::typed::{ElementKind, typed_range};
use super::*;
use crate::shared_bytes::{AsyncWaiter, AtomicOp, WaitOutcome, can_block, plain_atomic};
use std::time::{Duration, Instant};

// an Atomics.waitAsync promise that a notify or its deadline has yet to settle; the deadline
// is in real time, since the thread that notifies shares no clock with this one
pub(super) struct AsyncWait {
    waiter: AsyncWaiter,
    promise: PromiseHandle,
    deadline: Option<Instant>,
}

impl AsyncWait {
    pub(super) fn promise(&self) -> &PromiseHandle {
        &self.promise
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum AtomicsOp {
    Add,
    And,
    CompareExchange,
    Exchange,
    IsLockFree,
    Load,
    Or,
    Store,
    Sub,
    Xor,
    Notify,
    Wait,
    WaitAsync,
    Pause,
}

pub(super) const ATOMICS_METHODS: &[(&str, AtomicsOp, u32)] = &[
    ("add", AtomicsOp::Add, 3),
    ("and", AtomicsOp::And, 3),
    ("compareExchange", AtomicsOp::CompareExchange, 4),
    ("exchange", AtomicsOp::Exchange, 3),
    ("isLockFree", AtomicsOp::IsLockFree, 1),
    ("load", AtomicsOp::Load, 2),
    ("or", AtomicsOp::Or, 3),
    ("store", AtomicsOp::Store, 3),
    ("sub", AtomicsOp::Sub, 3),
    ("xor", AtomicsOp::Xor, 3),
    ("notify", AtomicsOp::Notify, 3),
    ("wait", AtomicsOp::Wait, 4),
    ("waitAsync", AtomicsOp::WaitAsync, 4),
    ("pause", AtomicsOp::Pause, 0),
];

fn little_word(bytes: &[u8]) -> u64 {
    let mut word = [0; 8];
    word[..bytes.len()].copy_from_slice(bytes);
    u64::from_le_bytes(word)
}

impl ScriptRuntime {
    // ValidateIntegerTypedArray: wait and notify take only Int32Array and BigInt64Array
    fn atomic_array(
        &mut self,
        value: &Value,
        waitable: bool,
    ) -> Result<TypedArrayHandle, ScriptError> {
        let Value::TypedArray(array) = value else {
            return Err(self.type_error("Atomics operations require an integer typed array"));
        };
        let kind = array.borrow().kind;
        let allowed = if waitable {
            matches!(kind, ElementKind::Int32 | ElementKind::BigInt64)
        } else {
            !matches!(
                kind,
                ElementKind::Uint8Clamped
                    | ElementKind::Float16
                    | ElementKind::Float32
                    | ElementKind::Float64
            )
        };
        if !allowed {
            return Err(self.type_error(format!(
                "Atomics operations are not allowed on a {}",
                kind.name()
            )));
        }
        self.atomic_bounds(array)?;
        Ok(array.clone())
    }

    fn atomic_bounds(&mut self, array: &TypedArrayHandle) -> Result<(usize, usize), ScriptError> {
        match typed_range(&array.borrow()) {
            Some(range) => Ok(range),
            None => Err(self.type_error(
                "Atomics operations need a typed array whose buffer is attached and in bounds",
            )),
        }
    }

    // ValidateAtomicAccess: the element's index, checked against the current length
    fn atomic_index(
        &mut self,
        array: &TypedArrayHandle,
        index: Value,
    ) -> Result<usize, ScriptError> {
        let number = match index {
            Value::Undefined => 0.0,
            other => self.coerce_number(other)?,
        };
        let number = if number.is_nan() { 0.0 } else { number.trunc() };
        let length = super::typed::element_count(&array.borrow());
        if number < 0.0 || number >= length as f64 {
            return Err(self.range_error("Invalid atomic access index"));
        }
        Ok(number as usize)
    }

    // ToBigInt for the 64-bit kinds, otherwise ToIntegerOrInfinity
    fn atomic_operand(&mut self, kind: ElementKind, value: Value) -> Result<Value, ScriptError> {
        if kind.is_bigint() {
            return Ok(Value::BigInt(self.coerce_bigint(value)?));
        }
        let number = self.coerce_number(value)?;
        Ok(Value::Number(if number.is_nan() {
            0.0
        } else {
            number.trunc() + 0.0
        }))
    }

    fn atomics_wait(
        &mut self,
        op: AtomicsOp,
        array: &TypedArrayHandle,
        view: &SharedView,
        index: usize,
        expected: Value,
        timeout: Value,
    ) -> Result<Value, ScriptError> {
        let kind = array.borrow().kind;
        let expected = self.atomic_operand(kind, expected)?;
        let timeout = self.coerce_number(timeout)?;
        // NaN and positive infinity never time out, as does a time too long to count
        let timeout = if timeout.is_nan() {
            None
        } else {
            Duration::try_from_secs_f64(timeout.trunc().max(0.0) / 1000.0).ok()
        };
        let blocking = op == AtomicsOp::Wait;
        let cannot_block = "Atomics.wait cannot block this thread";
        if blocking && !can_block() {
            return Err(self.type_error(cannot_block));
        }
        let (start, _) = self.atomic_bounds(array)?;
        let size = kind.size();
        let offset = start + index * size;
        if !view.in_bounds(offset, size) {
            return Err(self.range_error("Invalid atomic access index"));
        }
        let expected = little_word(&kind.encode_value(&expected));
        if blocking {
            return match view.store.wait(offset, size, expected, timeout) {
                Some(WaitOutcome::Woken) => Ok(Value::String("ok".into())),
                Some(WaitOutcome::NotEqual) => Ok(Value::String("not-equal".into())),
                Some(WaitOutcome::TimedOut) => Ok(Value::String("timed-out".into())),
                Some(WaitOutcome::Stopped) => {
                    // script must not catch the end of its own thread and carry on
                    self.interrupted = true;
                    Err(runtime_error("the worker was terminated while it waited"))
                }
                None => Err(self.type_error(cannot_block)),
            };
        }
        let settled = |runtime: &Self, value: &str| {
            runtime.object_from_entries(vec![
                ("async".to_string(), Value::Bool(false)),
                ("value".to_string(), Value::String(value.into())),
            ])
        };
        let Some(waiter) = view.store.wait_async(offset, size, expected) else {
            return Ok(settled(self, "not-equal"));
        };
        if timeout.is_some_and(|timeout| timeout.is_zero()) {
            return Ok(settled(self, "timed-out"));
        }
        let promise = Self::pending_promise();
        self.async_waits.push(AsyncWait {
            waiter,
            promise: promise.clone(),
            deadline: timeout.and_then(|timeout| Instant::now().checked_add(timeout)),
        });
        Ok(self.object_from_entries(vec![
            ("async".to_string(), Value::Bool(true)),
            ("value".to_string(), Value::Promise(promise)),
        ]))
    }

    // settles each waitAsync promise whose waiter was notified or whose deadline passed, and
    // returns how many
    pub(super) fn settle_async_waits(&mut self) -> usize {
        if self.async_waits.is_empty() {
            return 0;
        }
        let now = Instant::now();
        let (done, pending) = std::mem::take(&mut self.async_waits)
            .into_iter()
            .partition::<Vec<_>, _>(|wait| {
                wait.waiter.woken() || wait.deadline.is_some_and(|deadline| deadline <= now)
            });
        self.async_waits = pending;
        let settled = done.len();
        for wait in done {
            // a notify that beat the deadline to the waiter still counts
            let value = if wait.waiter.cancel() {
                "timed-out"
            } else {
                "ok"
            };
            self.settle_promise(
                &wait.promise,
                PromiseOutcome::Fulfilled(Value::String(value.into())),
            );
        }
        settled
    }

    pub(super) fn call_atomics(
        &mut self,
        op: AtomicsOp,
        arguments: Vec<Value>,
    ) -> Result<Value, ScriptError> {
        let argument = |index: usize| arguments.get(index).cloned().unwrap_or(Value::Undefined);
        match op {
            AtomicsOp::IsLockFree => {
                let size = self.coerce_number(argument(0))?;
                return Ok(Value::Bool(
                    matches!(size as i64, 1 | 2 | 4 | 8) && size.fract() == 0.0,
                ));
            }
            AtomicsOp::Pause => {
                let count = argument(0);
                if !matches!(&count, Value::Undefined)
                    && !matches!(&count, Value::Number(number) if number.is_finite() && number.fract() == 0.0)
                {
                    return Err(self.type_error("Atomics.pause takes an integral number"));
                }
                std::hint::spin_loop();
                return Ok(Value::Undefined);
            }
            _ => {}
        }
        let waitable = matches!(
            op,
            AtomicsOp::Notify | AtomicsOp::Wait | AtomicsOp::WaitAsync
        );
        let array = self.atomic_array(&argument(0), waitable)?;
        if !matches!(
            op,
            AtomicsOp::Load | AtomicsOp::Notify | AtomicsOp::Wait | AtomicsOp::WaitAsync
        ) && self.is_immutable_buffer(&array.borrow().buffer)
        {
            return Err(self.type_error(
                "Atomics operations cannot modify a typed array backed by an immutable ArrayBuffer",
            ));
        }
        let shared = array.borrow().buffer.borrow().shared.clone();
        if matches!(op, AtomicsOp::Wait | AtomicsOp::WaitAsync) && shared.is_none() {
            return Err(self.type_error(
                "Atomics.wait and Atomics.waitAsync need a typed array over a SharedArrayBuffer",
            ));
        }
        let index = self.atomic_index(&array, argument(1))?;
        let kind = array.borrow().kind;
        match op {
            AtomicsOp::Notify => {
                let count = match argument(2) {
                    Value::Undefined => usize::MAX,
                    count => self.coerce_number(count)?.max(0.0) as usize,
                };
                // an unshared buffer has no other agent waiting on it
                let Some(view) = shared else {
                    return Ok(Value::Number(0.0));
                };
                let (start, _) = self.atomic_bounds(&array)?;
                let woken = view.store.notify(start + index * kind.size(), count);
                // a waitAsync of this same thread hears the notify without a pump
                self.settle_async_waits();
                return Ok(Value::Number(woken as f64));
            }
            AtomicsOp::Wait | AtomicsOp::WaitAsync => {
                let view = shared.expect("checked above");
                return self.atomics_wait(op, &array, &view, index, argument(2), argument(3));
            }
            _ => {}
        }
        let operand = match op {
            AtomicsOp::Load => None,
            _ => Some(self.atomic_operand(kind, argument(2))?),
        };
        let replacement = match op {
            AtomicsOp::CompareExchange => Some(self.atomic_operand(kind, argument(3))?),
            _ => None,
        };
        // the conversions may have detached or shrunk the buffer
        let (start, _) = self.atomic_bounds(&array)?;
        if index >= super::typed::element_count(&array.borrow()) {
            return Err(self.range_error("Invalid atomic access index"));
        }
        let size = kind.size();
        let offset = start + index * size;
        let word = |value: &Option<Value>| {
            value
                .as_ref()
                .map_or(0, |value| little_word(&kind.encode_value(value)))
        };
        let (operand_word, replacement_word) = (word(&operand), word(&replacement));
        let atomic_op = match op {
            AtomicsOp::Load => AtomicOp::Load,
            AtomicsOp::Store => AtomicOp::Store,
            AtomicsOp::Exchange => AtomicOp::Exchange,
            AtomicsOp::CompareExchange => AtomicOp::CompareExchange,
            AtomicsOp::Add => AtomicOp::Add,
            AtomicsOp::Sub => AtomicOp::Sub,
            AtomicsOp::And => AtomicOp::And,
            AtomicsOp::Or => AtomicOp::Or,
            _ => AtomicOp::Xor,
        };
        let buffer = array.borrow().buffer.clone();
        let mut buffer = buffer.borrow_mut();
        // only a shared buffer has another thread to race with
        let held = match &buffer.shared {
            Some(view) if view.in_bounds(offset, size) => {
                view.store
                    .atomic(offset, size, atomic_op, operand_word, replacement_word)
            }
            Some(_) => None,
            None => buffer
                .bytes
                .get_mut(offset..offset + size)
                .map(|slot| plain_atomic(slot, atomic_op, operand_word, replacement_word)),
        };
        drop(buffer);
        let Some(held) = held else {
            return Err(self.range_error("Invalid atomic access index"));
        };
        match (op, operand) {
            (AtomicsOp::Store, Some(operand)) => Ok(operand),
            _ => Ok(kind.read_value(&held.to_le_bytes()[..size])),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn atomics_read_modify_write_integer_arrays() {
        let document =
            crate::dom::Document::parse(r#"<p id="out"></p>"#).expect("document should parse");
        let document = Rc::new(RefCell::new(document));
        let mut runtime = ScriptRuntime::new(document.clone());
        runtime
            .execute(
                r#"
                const seen = [];
                const bytes = new Uint8Array(4);
                seen.push(Atomics.add(bytes, 0, 300), bytes[0], Atomics.sub(bytes, 1, 1), bytes[1]);
                seen.push(Atomics.store(bytes, 2, -0), Atomics.store(bytes, 2, 7.9), Atomics.load(bytes, 2));
                seen.push(Atomics.compareExchange(bytes, 2, 7, 9), Atomics.compareExchange(bytes, 2, 1, 5), bytes[2]);
                seen.push(Atomics.exchange(bytes, 3, 6), Atomics.or(bytes, 3, 1), Atomics.xor(bytes, 3, 7), Atomics.and(bytes, 3, 1), bytes[3]);
                const big = new BigInt64Array(1);
                seen.push(Atomics.add(big, 0, 5n), Atomics.load(big, 0), Atomics.notify(new Int32Array(1), 0));
                seen.push(Atomics.isLockFree(4), Atomics.isLockFree(3), Object.prototype.toString.call(Atomics));
                for (const call of [() => Atomics.add(new Float64Array(1), 0, 1), () => Atomics.load(bytes, 4),
                                    () => Atomics.wait(new Int32Array(1), 0, 0), () => Atomics.notify(bytes, 0)]) {
                    try { call(); } catch (error) { seen.push(error.name); }
                }
                document.getElementById("out").textContent = seen.join("|");
                "#,
            )
            .expect("script should run");
        let out = document.borrow().find_element_by_id("out").unwrap();
        assert_eq!(
            document.borrow().element_text_content(out).as_deref(),
            Some(
                "0|44|0|255|0|7|7|7|9|9|0|6|7|0|0|0|5|0|true|false|[object Atomics]|\
                 TypeError|RangeError|TypeError|TypeError"
            )
        );
    }
    #[test]
    fn waits_on_a_shared_buffer_never_block_the_window_and_settle_by_notify_or_deadline() {
        let document =
            crate::dom::Document::parse(r#"<p id="out"></p>"#).expect("document should parse");
        let document = Rc::new(RefCell::new(document));
        let mut runtime = ScriptRuntime::new(document.clone());
        runtime
            .execute(
                r#"
                const seen = [];
                const show = () => (document.getElementById("out").textContent = seen.join("|"));
                const words = new Int32Array(new SharedArrayBuffer(16));
                const big = new BigInt64Array(words.buffer);
                try { Atomics.wait(words, 0, 0, 0); } catch (error) { seen.push(error.name); }
                try { Atomics.waitAsync(new Int16Array(words.buffer), 0, 0); } catch (error) { seen.push(error.name); }
                const unequal = Atomics.waitAsync(words, 0, 1);
                const expired = Atomics.waitAsync(big, 1, 0n, 0);
                seen.push(unequal.async, unequal.value, expired.async, expired.value);
                const first = Atomics.waitAsync(words, 1, 0);
                const second = Atomics.waitAsync(words, 1, 0, 60000);
                const other = Atomics.waitAsync(new Int32Array(words.buffer, 8, 1), 0, 0, 500);
                seen.push(first.async, first.value instanceof Promise, Atomics.notify(words, 0));
                first.value.then((value) => { seen.push("first " + value); show(); });
                second.value.then((value) => { seen.push("second " + value); show(); });
                other.value.then((value) => { seen.push("other " + value); show(); });
                seen.push(Atomics.notify(words, 1, 1), Atomics.notify(words, 1), Atomics.notify(words, 1));
                seen.push(crossOriginIsolated);
                show();
                "#,
            )
            .expect("script should run");
        // the deadline is far enough off that a slow machine is still inside it here
        assert!(runtime.has_live_workers());
        std::thread::sleep(Duration::from_millis(510));
        assert_eq!(runtime.pump().expect("the pump should run"), 1);
        assert!(!runtime.has_live_workers());
        let out = document.borrow().find_element_by_id("out").unwrap();
        assert_eq!(
            document.borrow().element_text_content(out).as_deref(),
            Some(
                "TypeError|TypeError|false|not-equal|false|timed-out|true|true|0|1|1|0|true\
                 |first ok|second ok|other timed-out"
            )
        );
    }
}
