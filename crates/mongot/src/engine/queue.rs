//! Lucene's `PriorityQueue`.

/// A heap with the least item on top. It orders equal items, and items that changed while they were
/// in it, as Lucene's does. What is less is told on every call, as it can depend on more than the items.
#[derive(Debug, Default)]
pub struct Queue<T>(Vec<T>);

impl<T> Queue<T> {
    pub const fn new() -> Self {
        Self(Vec::new())
    }

    pub fn clear(&mut self) {
        self.0.clear();
    }

    pub fn len(&self) -> usize {
        self.0.len()
    }

    pub fn top(&self) -> Option<&T> {
        self.0.first()
    }

    pub fn push(&mut self, item: T, less: impl Fn(&T, &T) -> bool) {
        let mut at = self.0.len();
        self.0.push(item);
        while at > 0 && self.is_less(at, (at - 1) / 2, &less) {
            self.0.swap(at, (at - 1) / 2);
            at = (at - 1) / 2;
        }
    }

    pub fn pop(&mut self, less: impl Fn(&T, &T) -> bool) -> Option<T> {
        let top = (!self.0.is_empty()).then(|| self.0.swap_remove(0));
        self.sink(less);
        top
    }

    /// Puts an item in the place of the one on top (`updateTop`).
    pub fn replace_top(&mut self, item: T, less: impl Fn(&T, &T) -> bool) {
        if let Some(top) = self.0.first_mut() {
            *top = item;
        }
        self.sink(less);
    }

    fn sink(&mut self, less: impl Fn(&T, &T) -> bool) {
        let mut at = 0;
        loop {
            let left = 2 * at + 1;
            let child = if self.is_less(left + 1, left, &less) { left + 1 } else { left };
            if !self.is_less(child, at, &less) {
                return;
            }
            self.0.swap(at, child);
            at = child;
        }
    }

    /// Whether there is an item at a place that is less than that at another.
    fn is_less(&self, one: usize, other: usize, less: impl Fn(&T, &T) -> bool) -> bool {
        self.0.get(one).zip(self.0.get(other)).is_some_and(|(one, other)| less(one, other))
    }
}
