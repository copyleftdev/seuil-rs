//! Lexical variable scoping.
//!
//! Variables live in a chain of frames allocated in the evaluation arena.
//! A lambda keeps a reference to the frame it was created in, so it sees
//! bindings added to that frame afterwards. That is what lets a function
//! refer to itself, or two functions to each other, wherever they are
//! defined, and it makes creating a closure O(1).

use std::cell::RefCell;

use bumpalo::collections::Vec as BumpVec;
use bumpalo::Bump;

use super::value::Value;

/// One level of bindings, with a link to the enclosing level.
pub struct Frame<'a> {
    parent: Option<&'a Frame<'a>>,
    bindings: RefCell<BumpVec<'a, (&'a str, &'a Value<'a>)>>,
}

impl<'a> Frame<'a> {
    fn new_in(arena: &'a Bump, parent: Option<&'a Frame<'a>>) -> &'a Frame<'a> {
        arena.alloc(Frame {
            parent,
            bindings: RefCell::new(BumpVec::new_in(arena)),
        })
    }

    /// Bind `name` in this frame, replacing an earlier binding of the name.
    fn bind(&self, name: &'a str, value: &'a Value<'a>) {
        let mut bindings = self.bindings.borrow_mut();
        match bindings.iter_mut().find(|(n, _)| *n == name) {
            Some(slot) => slot.1 = value,
            None => bindings.push((name, value)),
        }
    }

    /// Look `name` up in this frame, then in each enclosing one.
    pub fn lookup(&self, name: &str) -> Option<&'a Value<'a>> {
        let mut frame = Some(self);
        while let Some(current) = frame {
            let bindings = current.bindings.borrow();
            if let Some(&(_, value)) = bindings.iter().find(|(n, _)| *n == name) {
                return Some(value);
            }
            frame = current.parent;
        }
        None
    }
}

/// The scope an evaluation is currently in: a cursor into the frame chain.
pub struct ScopeStack<'a> {
    arena: &'a Bump,
    current: &'a Frame<'a>,
    depth: u32,
}

impl<'a> ScopeStack<'a> {
    pub fn new(arena: &'a Bump) -> Self {
        Self {
            arena,
            current: Frame::new_in(arena, None),
            depth: 0,
        }
    }

    /// Enter a new scope nested in the current one.
    pub fn push_scope(&mut self) {
        self.current = Frame::new_in(self.arena, Some(self.current));
        self.depth += 1;
    }

    /// Leave the current scope for the one that encloses it.
    pub fn pop_scope(&mut self) {
        if let Some(parent) = self.current.parent {
            self.current = parent;
            self.depth = self.depth.saturating_sub(1);
        }
    }

    /// Bind a variable in the current scope.
    pub fn bind(&mut self, name: &'a str, value: &'a Value<'a>) {
        self.current.bind(name, value);
    }

    /// Look up a variable, innermost scope first.
    pub fn lookup(&self, name: &str) -> Option<&'a Value<'a>> {
        self.current.lookup(name)
    }

    /// Number of scopes entered with `push_scope` and not yet left.
    pub fn depth(&self) -> u32 {
        self.depth
    }

    /// The frame of the current scope, for a closure to keep.
    pub fn current(&self) -> &'a Frame<'a> {
        self.current
    }

    /// Continue in a new scope nested in `frame`, such as the one a closure
    /// was created in. Returns the scope to hand back to [`Self::leave`].
    pub fn enter(&mut self, frame: &'a Frame<'a>) -> &'a Frame<'a> {
        let previous = self.current;
        self.current = Frame::new_in(self.arena, Some(frame));
        previous
    }

    /// Return to the scope that [`Self::enter`] left.
    pub fn leave(&mut self, previous: &'a Frame<'a>) {
        self.current = previous;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn basic_bind_and_lookup() {
        let arena = Bump::new();
        let mut scope = ScopeStack::new(&arena);

        let val = Value::number(&arena, 42.0);
        scope.bind("x", val);

        assert_eq!(scope.lookup("x").unwrap().as_f64(), 42.0);
        assert!(scope.lookup("y").is_none());
    }

    #[test]
    fn scope_push_pop() {
        let arena = Bump::new();
        let mut scope = ScopeStack::new(&arena);

        scope.bind("a", Value::number(&arena, 1.0));

        scope.push_scope();
        scope.bind("b", Value::number(&arena, 2.0));

        assert_eq!(scope.lookup("a").unwrap().as_f64(), 1.0);
        assert_eq!(scope.lookup("b").unwrap().as_f64(), 2.0);

        scope.pop_scope();

        assert_eq!(scope.lookup("a").unwrap().as_f64(), 1.0);
        assert!(scope.lookup("b").is_none());
    }

    #[test]
    fn shadowing() {
        let arena = Bump::new();
        let mut scope = ScopeStack::new(&arena);

        scope.bind("x", Value::number(&arena, 1.0));
        scope.push_scope();
        scope.bind("x", Value::number(&arena, 2.0));

        assert_eq!(scope.lookup("x").unwrap().as_f64(), 2.0);

        scope.pop_scope();
        assert_eq!(scope.lookup("x").unwrap().as_f64(), 1.0);
    }

    #[test]
    fn rebinding_replaces_within_a_scope() {
        let arena = Bump::new();
        let mut scope = ScopeStack::new(&arena);

        scope.bind("x", Value::number(&arena, 1.0));
        scope.bind("x", Value::number(&arena, 2.0));
        assert_eq!(scope.lookup("x").unwrap().as_f64(), 2.0);
        assert_eq!(scope.current().bindings.borrow().len(), 1);
    }

    #[test]
    fn a_kept_frame_sees_later_bindings() {
        let arena = Bump::new();
        let mut scope = ScopeStack::new(&arena);

        scope.push_scope();
        let kept = scope.current();
        scope.bind("late", Value::number(&arena, 7.0));
        scope.pop_scope();

        // The scope has been left, yet the frame still resolves the name.
        assert!(scope.lookup("late").is_none());
        assert_eq!(kept.lookup("late").unwrap().as_f64(), 7.0);
    }

    #[test]
    fn enter_and_leave_switch_scope() {
        let arena = Bump::new();
        let mut scope = ScopeStack::new(&arena);

        scope.push_scope();
        scope.bind("inner", Value::number(&arena, 1.0));
        let closure_frame = scope.current();
        scope.pop_scope();
        scope.bind("outer", Value::number(&arena, 2.0));

        let previous = scope.enter(closure_frame);
        scope.bind("param", Value::number(&arena, 3.0));
        assert_eq!(scope.lookup("inner").unwrap().as_f64(), 1.0);
        assert_eq!(scope.lookup("outer").unwrap().as_f64(), 2.0);
        assert_eq!(scope.lookup("param").unwrap().as_f64(), 3.0);
        scope.leave(previous);

        assert!(scope.lookup("inner").is_none());
        assert!(scope.lookup("param").is_none());
        // Bindings made after `enter` went into a fresh frame, not the closure's.
        assert!(closure_frame.lookup("param").is_none());
    }

    #[test]
    fn depth_tracking() {
        let arena = Bump::new();
        let mut scope = ScopeStack::new(&arena);
        assert_eq!(scope.depth(), 0);

        scope.push_scope();
        assert_eq!(scope.depth(), 1);

        scope.push_scope();
        assert_eq!(scope.depth(), 2);

        scope.pop_scope();
        assert_eq!(scope.depth(), 1);

        scope.pop_scope();
        assert_eq!(scope.depth(), 0);
    }
}
