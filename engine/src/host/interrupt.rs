use std::cell::RefCell;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::time::{Duration, Instant};

#[derive(Default)]
pub(super) struct Interrupt {
    requested: AtomicU64,
    immediate: AtomicBool,
}

struct Page {
    signal: Arc<Interrupt>,
    accepted: u64,
    leaving: Option<Instant>,
}

thread_local! {
    static PAGE: RefCell<Option<Page>> = const { RefCell::new(None) };
}

impl Interrupt {
    pub(super) fn watch(self: Arc<Self>) {
        PAGE.with_borrow_mut(|page| {
            *page = Some(Page {
                signal: self,
                accepted: 0,
                leaving: None,
            })
        });
    }

    pub(super) fn request(&self, id: u64) {
        self.requested.fetch_max(id, Ordering::Release);
    }

    pub(super) fn stop_current(&self) {
        self.immediate.store(true, Ordering::Release);
    }
}

// a queued command may already be running when the sender publishes its id
pub(super) fn accept(id: u64) {
    PAGE.with_borrow_mut(|page| {
        if let Some(page) = page {
            page.accepted = page.accepted.max(id);
            page.signal.immediate.store(false, Ordering::Release);
        }
    });
}

pub(super) fn closing() -> bool {
    PAGE.with_borrow(|page| {
        page.as_ref()
            .is_some_and(|page| page.signal.requested.load(Ordering::Acquire) == u64::MAX)
    })
}

pub(crate) struct Leaving(Option<Instant>);

impl Drop for Leaving {
    fn drop(&mut self) {
        PAGE.with_borrow_mut(|page| {
            if let Some(page) = page {
                page.leaving = self.0;
            }
        });
    }
}

// give unload handlers a turn to save state within the host's shutdown window
pub(crate) fn leaving() -> Leaving {
    PAGE.with_borrow_mut(|page| {
        let old = page.as_ref().and_then(|p| p.leaving);
        if let Some(page) = page {
            page.leaving.get_or_insert_with(Instant::now);
        }
        Leaving(old)
    })
}

pub(crate) fn watching() -> bool {
    PAGE.with_borrow(Option::is_some)
}

pub(crate) fn stopped() -> bool {
    PAGE.with_borrow(|page| {
        page.as_ref().is_some_and(|page| {
            let signal = &page.signal;
            signal.requested.load(Ordering::Acquire) > page.accepted
                || page
                    .leaving
                    .is_some_and(|at| at.elapsed() >= Duration::from_millis(500))
                || (signal.immediate.load(Ordering::Relaxed)
                    && signal.immediate.swap(false, Ordering::AcqRel))
        })
    }) || crate::shared_bytes::stopped()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn closing_gives_pagehide_a_bounded_chance_to_save() {
        let signal = Arc::new(Interrupt::default());
        signal.clone().watch();
        signal.request(u64::MAX);
        assert!(closing());
        assert!(stopped());
        accept(u64::MAX);
        {
            let _event = leaving();
            assert!(!stopped());
            PAGE.with_borrow_mut(|page| {
                page.as_mut().unwrap().leaving = Some(Instant::now() - Duration::from_secs(1));
            });
            let _nested = leaving();
            assert!(stopped());
        }
        assert!(!stopped());
        PAGE.with_borrow_mut(|page| *page = None);
    }

    #[test]
    fn accepting_a_navigation_before_its_sender_resumes_does_not_cancel_it() {
        let signal = Arc::new(Interrupt::default());
        signal.clone().watch();
        accept(2);
        signal.request(2);
        assert!(!stopped());
        signal.request(4);
        accept(3);
        assert!(stopped());
        accept(4);
        assert!(!stopped());
        signal.stop_current();
        assert!(stopped());
        assert!(!stopped());
        PAGE.with_borrow_mut(|page| *page = None);
    }
}
