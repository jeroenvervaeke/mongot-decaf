//! Thread locals that have a value while some work runs.

use std::cell::RefCell;
use std::thread::LocalKey;

/// Runs `work` with `value` in `slot`. The old value comes back when the work ends, also by a
/// panic, because the thread goes on with another request.
pub fn with<V, T>(slot: &'static LocalKey<RefCell<V>>, value: V, work: impl FnOnce() -> T) -> T {
    let _restore = Restore { slot, old: Some(slot.replace(value)) };
    work()
}

struct Restore<V: 'static> {
    slot: &'static LocalKey<RefCell<V>>,
    old: Option<V>,
}

impl<V> Drop for Restore<V> {
    fn drop(&mut self) {
        if let Some(old) = self.old.take() {
            self.slot.set(old);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    thread_local! {
        static PLACE: RefCell<&'static str> = const { RefCell::new("outside") };
    }

    #[test]
    fn the_old_value_comes_back_after_work_and_after_a_panic() {
        assert_eq!(with(&PLACE, "inside", || PLACE.with_borrow(|place| *place)), "inside");
        assert_eq!(PLACE.take(), "outside");
        PLACE.set("outside");
        assert!(std::panic::catch_unwind(|| with(&PLACE, "inside", || panic!("a bug"))).is_err());
        assert_eq!(PLACE.take(), "outside");
    }
}
