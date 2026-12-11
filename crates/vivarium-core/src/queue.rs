//! Interactive work takes precedence, with FIFO ordering within each class.

use crate::Priority;
use std::collections::VecDeque;

#[derive(Debug)]
pub struct Queue<T> {
    interactive: VecDeque<T>,
    background: VecDeque<T>,
}

impl<T> Default for Queue<T> {
    fn default() -> Self {
        Self {
            interactive: VecDeque::new(),
            background: VecDeque::new(),
        }
    }
}

impl<T> Queue<T> {
    pub fn push(&mut self, priority: Priority, value: T) {
        match priority {
            Priority::Interactive => self.interactive.push_back(value),
            Priority::Background => self.background.push_back(value),
        }
    }

    pub fn peek(&self) -> Option<&T> {
        self.interactive.front().or_else(|| self.background.front())
    }

    pub fn pop(&mut self) -> Option<T> {
        self.interactive
            .pop_front()
            .or_else(|| self.background.pop_front())
    }

    pub fn iter(&self) -> impl Iterator<Item = &T> + '_ {
        self.interactive.iter().chain(self.background.iter())
    }

    /// Mutable iteration in the same interactive-then-background order,
    /// so callers can maintain per-ticket state (capacity-lost, aging).
    pub fn iter_mut(&mut self) -> impl Iterator<Item = &mut T> + '_ {
        self.interactive
            .iter_mut()
            .chain(self.background.iter_mut())
    }

    pub fn len(&self) -> usize {
        self.interactive.len() + self.background.len()
    }

    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }

    /// Position as shown to users, starting at 1.
    pub fn position(&self, predicate: impl Fn(&T) -> bool) -> Option<usize> {
        self.iter().position(predicate).map(|index| index + 1)
    }

    pub fn remove(&mut self, predicate: impl Fn(&T) -> bool) -> Option<T> {
        for queue in [&mut self.interactive, &mut self.background] {
            if let Some(index) = queue.iter().position(&predicate) {
                return queue.remove(index);
            }
        }
        None
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use Priority::{Background, Interactive};

    #[test]
    fn class_priority_and_fifo() {
        let mut queue = Queue::default();
        assert!(queue.is_empty());
        assert_eq!(queue.pop(), None);
        queue.push(Background, "b1");
        queue.push(Interactive, "i1");
        queue.push(Background, "b2");
        queue.push(Interactive, "i2");
        assert_eq!(queue.peek(), Some(&"i1"));
        assert_eq!(queue.position(|&job| job == "b2"), Some(4));
        assert_eq!(queue.remove(|&job| job == "i2"), Some("i2"));
        assert_eq!(queue.len(), 3);
        assert_eq!(queue.pop(), Some("i1"));
        assert_eq!(queue.pop(), Some("b1"));
        assert_eq!(queue.pop(), Some("b2"));
        assert!(queue.is_empty());
    }

    #[test]
    fn iter_mut_visits_in_class_order() {
        let mut queue = Queue::default();
        queue.push(Background, 1);
        queue.push(Interactive, 2);
        queue.push(Background, 3);
        for value in queue.iter_mut() {
            *value += 10;
        }
        assert_eq!(queue.pop(), Some(12));
        assert_eq!(queue.pop(), Some(11));
        assert_eq!(queue.pop(), Some(13));
    }
}
