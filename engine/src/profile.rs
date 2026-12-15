// a phase profiler for the engine's own work: named scopes add up their time and calls on the
// thread that runs them while profiling is on, and cost one thread-local read when it is off

use std::cell::{Cell, RefCell};
use std::time::Instant;

#[derive(Clone, Copy, Default)]
struct Phase {
    name: &'static str,
    calls: u64,
    // time inside the scope, and the part of it spent in scopes nested within
    total: u64,
    nested: u64,
}

thread_local! {
    static ENABLED: Cell<bool> = const { Cell::new(false) };
    static PHASES: RefCell<Vec<Phase>> = const { RefCell::new(Vec::new()) };
    // the nested time of each open scope, innermost last
    static OPEN: RefCell<Vec<u64>> = const { RefCell::new(Vec::new()) };
    // script functions seen running at each sample: the microseconds each was the innermost,
    // and the microseconds it was anywhere on the stack
    static SAMPLES: RefCell<std::collections::HashMap<std::rc::Rc<str>, (u64, u64)>> =
        RefCell::new(std::collections::HashMap::default());
    // when the last sample was taken, or script was last entered from the host
    static LAST_SAMPLE: Cell<Option<Instant>> = const { Cell::new(None) };
}

pub fn enabled() -> bool {
    ENABLED.with(Cell::get)
}

// script starting to run from the host, so the time before it counts for no function
pub fn script_entered() {
    if enabled() {
        LAST_SAMPLE.with(|last| last.set(Some(Instant::now())));
    }
}

// whether a script sample is worth taking yet: walking a deep stack every few thousand steps
// slows a script down by orders of magnitude, and a later sample takes the time skipped
pub fn sample_due() -> bool {
    LAST_SAMPLE.with(|last| {
        last.get()
            .is_none_or(|since| since.elapsed() >= std::time::Duration::from_micros(500))
    })
}

// one sample of the script stack, outermost first, weighed by the time since the one before,
// so the host work a script waits on, such as a layout it forces, counts for that script
pub fn sample(stack: &[std::rc::Rc<str>]) {
    let now = Instant::now();
    let since = LAST_SAMPLE.with(|last| last.replace(Some(now)));
    let micros = since.map_or(0, |since| now.duration_since(since).as_micros() as u64);
    sample_weighted(stack, micros.max(1));
}

// each function named once however deep it recurses
fn sample_weighted(stack: &[std::rc::Rc<str>], weight: u64) {
    SAMPLES.with(|samples| {
        let mut samples = samples.borrow_mut();
        for (depth, name) in stack.iter().enumerate() {
            if stack[..depth].contains(name) {
                continue;
            }
            samples.entry(name.clone()).or_default().1 += weight;
        }
        if let Some(innermost) = stack.last() {
            samples.entry(innermost.clone()).or_default().0 += weight;
        }
    });
}

pub struct Scope {
    name: &'static str,
    started: Option<Instant>,
}

// times the code until the guard drops, under a name shared by every call site that uses it
pub fn scope(name: &'static str) -> Scope {
    let started = ENABLED.with(Cell::get).then(|| {
        OPEN.with(|open| open.borrow_mut().push(0));
        Instant::now()
    });
    Scope { name, started }
}

impl Drop for Scope {
    fn drop(&mut self) {
        let Some(started) = self.started else {
            return;
        };
        let total = started.elapsed().as_nanos() as u64;
        let nested = OPEN.with(|open| {
            let mut open = open.borrow_mut();
            let nested = open.pop().unwrap_or(0);
            if let Some(parent) = open.last_mut() {
                *parent += total;
            }
            nested
        });
        PHASES.with(|phases| {
            let mut phases = phases.borrow_mut();
            let phase = match phases.iter_mut().find(|phase| phase.name == self.name) {
                Some(phase) => phase,
                None => {
                    phases.push(Phase {
                        name: self.name,
                        ..Phase::default()
                    });
                    phases.last_mut().expect("a phase was just pushed")
                }
            };
            phase.calls += 1;
            phase.total += total;
            phase.nested += nested;
        });
    }
}

// counts something that happened under a name, as a phase that takes no time
pub fn count(name: &'static str) {
    if !ENABLED.with(Cell::get) {
        return;
    }
    PHASES.with(|phases| {
        let mut phases = phases.borrow_mut();
        match phases.iter_mut().find(|phase| phase.name == name) {
            Some(phase) => phase.calls += 1,
            None => phases.push(Phase {
                name,
                calls: 1,
                ..Phase::default()
            }),
        }
    });
}

// starts or stops collecting on this thread, forgetting what was collected before
pub fn enable(on: bool) {
    ENABLED.with(|enabled| enabled.set(on));
    PHASES.with(|phases| phases.borrow_mut().clear());
    OPEN.with(|open| open.borrow_mut().clear());
    SAMPLES.with(|samples| samples.borrow_mut().clear());
    LAST_SAMPLE.with(|last| last.set(None));
}

// what each phase has added up since collecting began, the most time of its own first: its
// name, the seconds of its own, the seconds with what it called, and its calls
pub fn phases() -> Vec<(&'static str, f64, f64, u64)> {
    let mut phases = PHASES.with(|phases| phases.borrow().clone());
    phases.sort_by_key(|phase| std::cmp::Reverse(phase.total.saturating_sub(phase.nested)));
    phases
        .into_iter()
        .map(|phase| {
            let own = phase.total.saturating_sub(phase.nested);
            (
                phase.name,
                own as f64 / 1e9,
                phase.total as f64 / 1e9,
                phase.calls,
            )
        })
        .collect()
}

// one line per phase: milliseconds per frame of its own and with what it called, and calls
// per frame
pub fn report(frames: usize) -> String {
    let frames = frames.max(1) as f64;
    let mut lines = vec![format!(
        "{:<28} {:>9} {:>9} {:>9}",
        "phase", "self ms", "total ms", "calls"
    )];
    for (name, own, total, calls) in phases() {
        lines.push(format!(
            "{:<28} {:>9.3} {:>9.3} {:>9.1}",
            name,
            own * 1e3 / frames,
            total * 1e3 / frames,
            calls as f64 / frames
        ));
    }
    let mut samples: Vec<_> = SAMPLES.with(|samples| {
        samples
            .borrow()
            .iter()
            .map(|(name, counts)| (name.clone(), *counts))
            .collect()
    });
    if !samples.is_empty() {
        let all = samples.iter().map(|(_, (own, _))| own).sum::<u64>().max(1) as f64;
        samples.sort_by_key(|(_, (own, total))| std::cmp::Reverse((*own, *total)));
        lines.push(format!(
            "{:<52} {:>7} {:>7}",
            "script, by time sampled", "self %", "total %"
        ));
        for (name, (own, total)) in samples.into_iter().take(30) {
            lines.push(format!(
                "{:<52} {:>7.1} {:>7.1}",
                name.chars().take(52).collect::<String>(),
                own as f64 * 100.0 / all,
                total as f64 * 100.0 / all
            ));
        }
    }
    lines.join("\n")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn scopes_count_calls_and_keep_nested_time_out_of_self_time() {
        enable(true);
        {
            let _outer = scope("outer");
            for _ in 0..3 {
                let _inner = scope("inner");
                std::thread::sleep(std::time::Duration::from_millis(2));
            }
        }
        let phases = PHASES.with(|phases| phases.borrow().clone());
        let find = |name: &str| *phases.iter().find(|phase| phase.name == name).expect(name);
        let (outer, inner) = (find("outer"), find("inner"));
        assert_eq!((outer.calls, inner.calls), (1, 3));
        assert!(inner.total >= 6_000_000);
        assert_eq!(outer.nested, inner.total);
        assert!(outer.total >= outer.nested);
        assert!(report(1).lines().count() == 3);
        enable(false);
        drop(scope("ignored"));
        assert!(PHASES.with(|phases| phases.borrow().is_empty()));
    }

    #[test]
    fn script_samples_count_the_innermost_once_and_each_caller_once() {
        enable(true);
        let (outer, inner): (std::rc::Rc<str>, std::rc::Rc<str>) =
            ("outer 1:1".into(), "inner 1:9".into());
        sample_weighted(&[outer.clone(), inner.clone(), inner.clone()], 1);
        sample_weighted(std::slice::from_ref(&outer), 1);
        let counts = |name: &std::rc::Rc<str>| SAMPLES.with(|samples| samples.borrow()[name]);
        assert_eq!(counts(&outer), (1, 2));
        assert_eq!(counts(&inner), (1, 1));
        assert!(report(1).contains("outer 1:1"));
        enable(false);
        assert!(SAMPLES.with(|samples| samples.borrow().is_empty()));
    }
}
