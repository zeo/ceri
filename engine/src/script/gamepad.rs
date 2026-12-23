use super::object::{JsObject, ObjectClass, ObjectHandle, new_object};
use super::*;
use crate::navigation::{GamepadReading, Gamepads};
use std::cell::Cell;

// how many places navigator.getGamepads lists
const SLOTS: usize = 8;
const LONGEST_EFFECT: f64 = 5000.0;
// how often, in milliseconds, a page that waits for a gamepad has its host look for one
const SEARCH_INTERVAL: u64 = 500;

#[derive(Clone, Copy)]
pub(super) enum GamepadMember {
    List,
    Id,
    Index,
    Connected,
    Timestamp,
    Mapping,
    Axes,
    Buttons,
    VibrationActuator,
    Pressed,
    Touched,
    Value,
    Effects,
    Type,
    PlayEffect,
    Reset,
}

pub(super) enum GamepadObject {
    Pad(Pad),
    Button(f64),
    // the effects it can play
    Haptics(Value),
}

pub(super) struct Pad {
    id: String,
    index: usize,
    connected: Cell<bool>,
    timestamp: f64,
    standard: bool,
    axes: Value,
    buttons: Value,
    haptics: Option<ObjectHandle>,
}

impl GamepadObject {
    pub(super) fn trace(&self, tracer: &mut heap::Tracer) {
        match self {
            Self::Pad(pad) => {
                tracer.trace_value(&pad.axes);
                tracer.trace_value(&pad.buttons);
                if let Some(haptics) = &pad.haptics {
                    tracer.mark_object(haptics.clone());
                }
            }
            Self::Haptics(effects) => tracer.trace_value(effects),
            Self::Button(_) => {}
        }
    }
}

struct Effect {
    promise: PromiseHandle,
    starts: u64,
    ends: u64,
    strong: f64,
    weak: f64,
    playing: bool,
}

struct Slot {
    reading: GamepadReading,
    pad: ObjectHandle,
    haptics: Option<ObjectHandle>,
    effect: Option<Effect>,
}

#[derive(Default)]
pub(super) struct PageGamepads {
    host: Option<Rc<dyn Gamepads>>,
    slots: [Option<Slot>; SLOTS],
    // the page sees no gamepad until its user has touched one
    exposed: bool,
    plugged: bool,
    sampled_at: Option<u64>,
    sampling: bool,
}

impl PageGamepads {
    pub(super) fn trace(&self, tracer: &mut heap::Tracer) {
        for slot in self.slots.iter().flatten() {
            tracer.mark_object(slot.pad.clone());
            if let Some(haptics) = &slot.haptics {
                tracer.mark_object(haptics.clone());
            }
            if let Some(effect) = &slot.effect {
                tracer.trace_promise(&effect.promise);
            }
        }
    }

    // ends the slot's effect and gives the promise that waits for it
    fn end_effect(&mut self, index: usize) -> Option<PromiseHandle> {
        let effect = self.slots[index].as_mut()?.effect.take()?;
        if let (true, Some(host)) = (effect.playing, &self.host) {
            host.vibrate(index, 0.0, 0.0);
        }
        Some(effect.promise)
    }
}

impl Drop for PageGamepads {
    fn drop(&mut self) {
        for index in 0..SLOTS {
            self.end_effect(index);
        }
    }
}

fn pressed(value: f64) -> bool {
    value >= 30.0 / 255.0
}

// a raw axis can rest at either end, so only a standard gamepad's sticks count
fn touched(reading: &GamepadReading) -> bool {
    reading.buttons.iter().copied().any(pressed)
        || reading.standard && reading.axes.iter().any(|axis| axis.abs() > 0.5)
}

fn made(prototype: &ObjectHandle, object: GamepadObject) -> ObjectHandle {
    new_object(JsObject::with_prototype(
        Some(prototype.clone()),
        ObjectClass::Gamepad(Rc::new(object)),
    ))
}

pub(super) fn is_gamepad(value: &Value) -> bool {
    matches!(record(value).as_deref(), Some(GamepadObject::Pad(_)))
}

fn record(value: &Value) -> Option<Rc<GamepadObject>> {
    match value.resolve() {
        Value::Object(object) => match &object.borrow().class {
            ObjectClass::Gamepad(record) => Some(record.clone()),
            _ => None,
        },
        _ => None,
    }
}

impl ScriptRuntime {
    pub(crate) fn set_gamepads(&mut self, host: Option<Rc<dyn Gamepads>>) {
        self.gamepads.host = host;
    }

    fn awaits_gamepads(&self) -> bool {
        self.visible
            && self.gamepads.host.is_some()
            && self
                .event_listeners
                .get(&ListenerTarget::Window)
                .is_some_and(|listeners| {
                    listeners.iter().any(|listener| {
                        matches!(
                            listener.event.as_str(),
                            "gamepadconnected" | "gamepaddisconnected"
                        )
                    })
                })
    }

    pub(crate) fn gamepad_wake(&self, frame_interval: u64) -> Option<u64> {
        let effects = self.gamepads.slots.iter().flatten().filter_map(|slot| {
            let effect = slot.effect.as_ref()?;
            let due = if effect.playing {
                effect.ends
            } else {
                effect.starts
            };
            Some(due.saturating_sub(self.clock))
        });
        let watch = self.awaits_gamepads().then_some(if self.gamepads.plugged {
            frame_interval
        } else {
            SEARCH_INTERVAL
        });
        effects.chain(watch).min()
    }

    pub(super) fn pump_gamepads(&mut self) -> Result<(), ScriptError> {
        for index in 0..SLOTS {
            let clock = self.clock;
            let pads = &mut self.gamepads;
            let Some(effect) = pads.slots[index]
                .as_mut()
                .and_then(|slot| slot.effect.as_mut())
            else {
                continue;
            };
            if clock >= effect.ends {
                self.finish_effect(index, "complete");
            } else if clock >= effect.starts && !effect.playing {
                effect.playing = true;
                if let Some(host) = &pads.host {
                    host.vibrate(index, effect.strong, effect.weak);
                }
            }
        }
        if self.gamepads.sampled_at != Some(self.clock) && self.awaits_gamepads() {
            self.sample_gamepads()?;
        }
        Ok(())
    }

    fn finish_effect(&mut self, index: usize, result: &str) {
        if let Some(promise) = self.gamepads.end_effect(index) {
            let result = PromiseOutcome::Fulfilled(Value::String(result.into()));
            self.settle_promise(&promise, result);
        }
    }

    pub(super) fn stop_gamepad_effects(&mut self) {
        for index in 0..SLOTS {
            self.finish_effect(index, "preempted");
        }
    }

    fn sample_gamepads(&mut self) -> Result<(), ScriptError> {
        if self.gamepads.sampling || !self.visible {
            return Ok(());
        }
        let Some(host) = self.gamepads.host.clone() else {
            return Ok(());
        };
        let readings = host.read();
        self.gamepads.sampled_at = Some(self.clock);
        self.gamepads.plugged = readings.iter().any(Option::is_some);
        self.gamepads.exposed |= readings.iter().flatten().any(touched);
        if !self.gamepads.exposed {
            return Ok(());
        }
        let mut changes = Vec::new();
        let mut readings = readings.into_iter();
        for index in 0..SLOTS {
            let reading = readings.next().flatten();
            let lost = self.gamepads.slots[index].as_ref().is_some_and(|slot| {
                reading
                    .as_ref()
                    .is_none_or(|reading| reading.id != slot.reading.id)
            });
            if lost {
                self.finish_effect(index, "preempted");
                if let Some(slot) = self.gamepads.slots[index].take() {
                    let pad = Value::Object(slot.pad);
                    if let Some(GamepadObject::Pad(pad)) = record(&pad).as_deref() {
                        pad.connected.set(false);
                    }
                    changes.push(("gamepaddisconnected", pad));
                }
            }
            let Some(reading) = reading else { continue };
            match self.gamepads.slots[index].take() {
                Some(mut slot) => {
                    if slot.reading != reading {
                        slot.pad = self.new_gamepad(index, &reading, slot.haptics.clone());
                        slot.reading = reading;
                    }
                    self.gamepads.slots[index] = Some(slot);
                }
                None => {
                    let haptics = reading.vibrates.then(|| {
                        let effects = Self::frozen_array(vec![Value::String("dual-rumble".into())]);
                        made(
                            &self.intrinsics.navigator_apis.gamepad_haptics,
                            GamepadObject::Haptics(effects),
                        )
                    });
                    let pad = self.new_gamepad(index, &reading, haptics.clone());
                    changes.push(("gamepadconnected", Value::Object(pad.clone())));
                    self.gamepads.slots[index] = Some(Slot {
                        reading,
                        pad,
                        haptics,
                        effect: None,
                    });
                }
            }
        }
        let root_base = self.temp_roots.len();
        self.temp_roots
            .extend(changes.iter().map(|(_, pad)| pad.clone()));
        self.gamepads.sampling = true;
        let fired = changes.into_iter().try_for_each(|(event, pad)| {
            let fields = HostEventFields {
                value: Some(pad),
                ..HostEventFields::default()
            };
            self.fire(ListenerTarget::Window, event, fields).map(drop)
        });
        self.gamepads.sampling = false;
        self.temp_roots.truncate(root_base);
        fired
    }

    fn new_gamepad(
        &self,
        index: usize,
        reading: &GamepadReading,
        haptics: Option<ObjectHandle>,
    ) -> ObjectHandle {
        let interfaces = &self.intrinsics.navigator_apis;
        let buttons = reading.buttons.iter().map(|value| {
            let button = GamepadObject::Button(*value);
            Value::Object(made(&interfaces.gamepad_button, button))
        });
        let pad = Pad {
            id: reading.id.clone(),
            index,
            connected: Cell::new(true),
            timestamp: self.clock as f64,
            standard: reading.standard,
            axes: Self::frozen_array(reading.axes.iter().copied().map(Value::Number).collect()),
            buttons: Self::frozen_array(buttons.collect()),
            haptics,
        };
        made(&interfaces.gamepad, GamepadObject::Pad(pad))
    }

    pub(super) fn call_gamepad(
        &mut self,
        member: GamepadMember,
        this: &Value,
        arguments: &[Value],
    ) -> Result<Value, ScriptError> {
        if matches!(member, GamepadMember::List) {
            return self.list_gamepads(this);
        }
        let record = record(this);
        let value = match (record.as_deref(), member) {
            (Some(GamepadObject::Pad(pad)), GamepadMember::Id) => {
                Value::String(pad.id.as_str().into())
            }
            (Some(GamepadObject::Pad(pad)), GamepadMember::Index) => {
                Value::Number(pad.index as f64)
            }
            (Some(GamepadObject::Pad(pad)), GamepadMember::Connected) => {
                Value::Bool(pad.connected.get())
            }
            (Some(GamepadObject::Pad(pad)), GamepadMember::Timestamp) => {
                Value::Number(pad.timestamp)
            }
            (Some(GamepadObject::Pad(pad)), GamepadMember::Mapping) => {
                Value::String(if pad.standard { "standard" } else { "" }.into())
            }
            (Some(GamepadObject::Pad(pad)), GamepadMember::Axes) => pad.axes.clone(),
            (Some(GamepadObject::Pad(pad)), GamepadMember::Buttons) => pad.buttons.clone(),
            (Some(GamepadObject::Pad(pad)), GamepadMember::VibrationActuator) => {
                pad.haptics.clone().map_or(Value::Null, Value::Object)
            }
            (Some(GamepadObject::Button(value)), GamepadMember::Pressed) => {
                Value::Bool(pressed(*value))
            }
            (Some(GamepadObject::Button(value)), GamepadMember::Touched) => {
                Value::Bool(*value > 0.0)
            }
            (Some(GamepadObject::Button(value)), GamepadMember::Value) => Value::Number(*value),
            (Some(GamepadObject::Haptics(effects)), GamepadMember::Effects) => effects.clone(),
            (Some(GamepadObject::Haptics(_)), GamepadMember::Type) => {
                Value::String("dual-rumble".into())
            }
            (Some(GamepadObject::Haptics(_)), GamepadMember::Reset) => {
                if let Some(index) = self.haptics_slot(this) {
                    self.finish_effect(index, "preempted");
                }
                Value::Promise(self.fulfilled_promise(Value::String("complete".into())))
            }
            (Some(GamepadObject::Haptics(_)), GamepadMember::PlayEffect) => {
                return match self.play_effect(this, arguments) {
                    Ok(promise) => Ok(Value::Promise(promise)),
                    Err(error) => {
                        let reason = self.take_thrown(error);
                        Ok(Value::Promise(self.rejected_promise_value(reason)))
                    }
                };
            }
            (_, GamepadMember::PlayEffect | GamepadMember::Reset) => {
                let name = match member {
                    GamepadMember::Reset => "reset",
                    _ => "playEffect",
                };
                Value::Promise(self.rejected_promise(format!(
                    "Failed to execute '{name}' on 'GamepadHapticActuator': Illegal invocation"
                )))
            }
            _ => return Err(self.type_error("Illegal invocation")),
        };
        Ok(value)
    }

    fn list_gamepads(&mut self, this: &Value) -> Result<Value, ScriptError> {
        if !matches!(this.resolve(), Value::Navigator) {
            return Err(self.type_error("Illegal invocation"));
        }
        self.sample_gamepads()?;
        let slots = self.gamepads.slots.iter();
        let held = slots
            .flatten()
            .any(|slot| slot.reading.buttons.iter().copied().any(pressed));
        if held && self.visible {
            self.note_activation();
        }
        let slots = self.gamepads.slots.iter();
        Ok(Self::new_array(
            slots
                .map(|slot| {
                    slot.as_ref()
                        .map_or(Value::Null, |slot| Value::Object(slot.pad.clone()))
                })
                .collect(),
        ))
    }

    fn haptics_slot(&self, this: &Value) -> Option<usize> {
        let Value::Object(this) = this.resolve() else {
            return None;
        };
        self.gamepads.slots.iter().position(|slot| {
            slot.as_ref()
                .and_then(|slot| slot.haptics.as_ref())
                .is_some_and(|haptics| ObjectHandle::ptr_eq(haptics, &this))
        })
    }

    fn play_effect(
        &mut self,
        this: &Value,
        arguments: &[Value],
    ) -> Result<PromiseHandle, ScriptError> {
        const FAILED: &str = "Failed to execute 'playEffect' on 'GamepadHapticActuator': ";
        let Some(kind) = arguments.first() else {
            return Err(
                self.type_error(format!("{FAILED}1 argument required, but only 0 present."))
            );
        };
        let kind = self.coerce_string(kind.clone())?;
        if !matches!(kind.as_str(), "dual-rumble" | "trigger-rumble") {
            return Err(self.type_error(format!(
                "{FAILED}The provided value '{kind}' is not a valid enum value of type GamepadHapticEffectType."
            )));
        }
        let init = arguments.get(1).map_or(Value::Undefined, Value::resolve);
        let absent = matches!(init, Value::Undefined | Value::Null);
        if !absent && operations::is_primitive(&init) {
            return Err(self.type_error(format!(
                "{FAILED}The provided value is not of type 'GamepadEffectParameters'."
            )));
        }
        let mut read = [0.0; 6];
        let names = [
            "duration",
            "leftTrigger",
            "rightTrigger",
            "startDelay",
            "strongMagnitude",
            "weakMagnitude",
        ];
        for (slot, name) in read.iter_mut().zip(names).filter(|_| !absent) {
            let value = self.get_property(&init, name)?;
            if matches!(value, Value::Undefined) {
                continue;
            }
            *slot = self.coerce_number(value)?;
            if !slot.is_finite() {
                return Err(self.type_error(format!(
                    "{FAILED}Failed to read the '{name}' property from 'GamepadEffectParameters': The provided double value is non-finite."
                )));
            }
        }
        let [duration, left, right, delay, strong, weak] = read;
        let valid = duration >= 0.0
            && delay >= 0.0
            && duration + delay <= LONGEST_EFFECT
            && [left, right, strong, weak]
                .iter()
                .all(|magnitude| (0.0..=1.0).contains(magnitude));
        let refused = if !valid {
            Some("invalid-parameter")
        } else if kind != "dual-rumble" {
            Some("not-supported")
        } else if !self.visible {
            Some("preempted")
        } else {
            None
        };
        let slot = self.haptics_slot(this);
        let (None, Some(index)) = (refused, slot) else {
            let result = refused.unwrap_or("preempted");
            return Ok(self.fulfilled_promise(Value::String(result.into())));
        };
        self.finish_effect(index, "preempted");
        let promise = Self::pending_promise();
        let starts = self.clock + delay as u64;
        if let Some(slot) = &mut self.gamepads.slots[index] {
            slot.effect = Some(Effect {
                promise: promise.clone(),
                starts,
                ends: starts + duration as u64,
                strong,
                weak,
                playing: false,
            });
        }
        if let (true, Some(host)) = (starts == self.clock, self.gamepads.host.clone())
            && let Some(effect) = self.gamepads.slots[index]
                .as_mut()
                .and_then(|slot| slot.effect.as_mut())
        {
            effect.playing = true;
            host.vibrate(index, strong, weak);
        }
        Ok(promise)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::dom::Document;

    #[derive(Default)]
    struct Pads {
        plugged: RefCell<Vec<Option<GamepadReading>>>,
        motors: RefCell<Vec<(usize, f64, f64)>>,
    }

    impl Gamepads for Pads {
        fn read(&self) -> Vec<Option<GamepadReading>> {
            self.plugged.borrow().clone()
        }

        fn vibrate(&self, place: usize, strong: f64, weak: f64) {
            self.motors.borrow_mut().push((place, strong, weak));
        }
    }

    fn reading(button: f64) -> Option<GamepadReading> {
        Some(GamepadReading {
            id: "pad".to_string(),
            standard: true,
            axes: vec![0.25, 0.0],
            buttons: vec![button, 0.0],
            vibrates: true,
        })
    }

    fn page() -> (ScriptRuntime, Rc<Pads>) {
        let document = Document::parse("<p>").expect("the page parses");
        let mut runtime = ScriptRuntime::new(Rc::new(RefCell::new(document)));
        let pads = Rc::new(Pads::default());
        runtime.set_gamepads(Some(pads.clone()));
        runtime
            .execute(
                "const list = () => navigator.getGamepads().map(pad => pad && pad.index).join();
                const tell = event => console.log(event.type, String(event), event.gamepad.id,
                    event.gamepad.connected, event.cancelable, list());",
            )
            .expect("the page runs");
        (runtime, pads)
    }

    #[test]
    fn a_page_sees_a_gamepad_once_a_button_is_pressed() {
        let (mut runtime, pads) = page();
        assert_eq!(runtime.gamepad_wake(16), None);
        runtime
            .execute("addEventListener('gamepadconnected', tell); ongamepaddisconnected = tell;")
            .expect("the page runs");
        assert_eq!(runtime.gamepad_wake(16), Some(SEARCH_INTERVAL));
        *pads.plugged.borrow_mut() = vec![None, reading(0.05)];
        runtime.advance_time(16).expect("time passes");
        assert_eq!(runtime.gamepad_wake(16), Some(16));
        runtime
            .execute("console.log(list(), navigator.userActivation.isActive)")
            .expect("the page runs");
        *pads.plugged.borrow_mut() = vec![None, reading(1.0)];
        runtime.advance_time(16).expect("time passes");
        runtime
            .execute(
                "const pad = navigator.getGamepads()[1];
                console.log(pad === navigator.getGamepads()[1], pad.mapping, pad.timestamp,
                    pad.axes.join(), Object.isFrozen(pad.buttons), pad.buttons.length,
                    pad.buttons[0].pressed, pad.buttons[0].touched, pad.buttons[0].value,
                    pad.buttons[1].pressed, pad instanceof Gamepad,
                    new GamepadEvent('x', {gamepad: pad}).gamepad === pad,
                    navigator.userActivation.isActive);",
            )
            .expect("the page runs");
        *pads.plugged.borrow_mut() = vec![None, reading(0.0)];
        runtime
            .execute(
                "const next = navigator.getGamepads()[1];
                console.log(next === pad, next.vibrationActuator === pad.vibrationActuator,
                    pad.buttons[0].pressed, next.buttons[0].pressed);",
            )
            .expect("the page runs");
        pads.plugged.borrow_mut().clear();
        runtime.advance_time(16).expect("time passes");
        assert_eq!(
            runtime.logs(),
            [
                ",,,,,,, false",
                "gamepadconnected [object GamepadEvent] pad true true ,1,,,,,,",
                "true standard 32 0.25,0 true 2 true true 1 false true true true",
                "false true true false",
                "gamepaddisconnected [object GamepadEvent] pad false true ,,,,,,,",
            ]
        );
    }

    #[test]
    fn an_effect_runs_the_motors_until_it_ends_or_another_takes_over() {
        let (mut runtime, pads) = page();
        *pads.plugged.borrow_mut() = vec![reading(1.0)];
        runtime
            .execute(
                "const motor = navigator.getGamepads()[0].vibrationActuator;
                const play = (name, init, kind = 'dual-rumble') => motor.playEffect(kind, init)
                    .then(result => console.log(name, result), error => console.log(name, error.message));
                play('long', {duration: 5001});
                play('strong', {duration: 1, strongMagnitude: 2});
                play('trigger', {duration: 1}, 'trigger-rumble');
                play('kind', {}, 'x');
                play('nan', {duration: NaN});
                play('first', {duration: 100, strongMagnitude: 1});
                play('second', {duration: 100, startDelay: 50, weakMagnitude: 0.5});",
            )
            .expect("the page runs");
        assert_eq!(
            pads.motors.take(),
            [(0, 1.0, 0.0), (0, 0.0, 0.0)],
            "the second effect stops the first"
        );
        assert_eq!(runtime.gamepad_wake(16), Some(50));
        runtime.advance_time(50).expect("time passes");
        assert_eq!(pads.motors.take(), [(0, 0.0, 0.5)]);
        runtime.advance_time(100).expect("time passes");
        assert_eq!(pads.motors.take(), [(0, 0.0, 0.0)]);
        assert_eq!(
            runtime.logs(),
            [
                "long invalid-parameter",
                "strong invalid-parameter",
                "trigger not-supported",
                "kind Failed to execute 'playEffect' on 'GamepadHapticActuator': The provided value 'x' is not a valid enum value of type GamepadHapticEffectType.",
                "nan Failed to execute 'playEffect' on 'GamepadHapticActuator': Failed to read the 'duration' property from 'GamepadEffectParameters': The provided double value is non-finite.",
                "first preempted",
                "second complete",
            ]
        );
        runtime
            .execute("play('third', {duration: 100, strongMagnitude: 1})")
            .expect("the page runs");
        drop(runtime);
        assert_eq!(pads.motors.take(), [(0, 1.0, 0.0), (0, 0.0, 0.0)]);
    }
}
