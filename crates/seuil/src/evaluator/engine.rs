//! Core evaluator engine for JSONata expressions.
//!
//! Walks the AST produced by the parser and produces a `Value` result.
//! All values and scope frames are arena-allocated; the scope cursor lives inside the `Evaluator`
//! behind a `RefCell` so that nested native-fn calls never conflict.

use std::collections::HashMap;

use bumpalo::collections::String as BumpString;
use bumpalo::collections::Vec as BumpVec;
use bumpalo::Bump;

use crate::clock::Environment;
use crate::evaluator::scope::ScopeStack;
use crate::evaluator::value::{ArrayFlags, EvalScratch, FnContext, Value};
use crate::parser::ast::{Ast, AstKind, BinaryOp, SortTerms, UnaryOp};
use crate::signature::{self, Mismatch};
use crate::{Error, Result, Span};

/// Entry in the transform updates table: (matched node pointer, optional update, optional delete keys).
type TransformUpdate<'a> = (
    *const Value<'a>,
    Option<&'a Value<'a>>,
    Option<Vec<std::borrow::Cow<'a, str>>>,
);

// ---------------------------------------------------------------------------
// Evaluator
// ---------------------------------------------------------------------------

/// Where the native stack currently is: the address of a local variable.
///
/// Only the distance between two such addresses is used, to tell how much
/// stack evaluation has consumed. Taking an address and turning it into an
/// integer is safe code.
#[inline(never)]
fn stack_address() -> usize {
    let marker = 0u8;
    std::ptr::addr_of!(marker) as usize
}

/// Owns the expressions that `$eval` compiles during one evaluation.
///
/// Values keep references into the syntax tree they came from (a function
/// defined in evaluated text can be returned and called later), so a tree
/// must live as long as the arena. The arena cannot own it, because it never
/// runs destructors and the tree's heap memory would leak. This store is a
/// chain of write-once cells that hands out references through `&self` and
/// frees every tree when it is dropped.
#[derive(Default)]
pub struct EvalStore {
    ast: std::cell::OnceCell<Ast>,
    next: std::cell::OnceCell<Box<EvalStore>>,
}

impl EvalStore {
    pub fn new() -> Self {
        Self::default()
    }

    /// Keep `ast` in this link, which must be the empty last one, and give
    /// it back with the new last link.
    fn keep(&self, ast: Ast) -> (&Ast, &EvalStore) {
        debug_assert!(self.ast.get().is_none() && self.next.get().is_none());
        let kept = self.ast.get_or_init(|| ast);
        let next = self.next.get_or_init(Box::default);
        (kept, next)
    }
}

impl Drop for EvalStore {
    /// Link by link, so that a long chain does not recurse once per link.
    fn drop(&mut self) {
        let mut next = self.next.take();
        while let Some(mut link) = next {
            next = link.next.take();
        }
    }
}

pub struct Evaluator<'a, 'env> {
    arena: &'a Bump,
    env: &'env dyn Environment,
    scratch: EvalScratch<'a>,
    chain_ast: Option<&'a Ast>,
    depth: std::cell::Cell<usize>,
    max_depth: usize,
    time_limit_ms: Option<u64>,
    memory_limit_bytes: Option<usize>,
    stack_limit_bytes: Option<usize>,
    max_nesting: usize,
    /// Address of a local in `new`, the reference point for stack use.
    stack_base: usize,
    start_timestamp: u64,
    scope: std::cell::RefCell<ScopeStack<'a>>,
    /// The empty last link of the store for `$eval`, when there is one.
    eval_store: std::cell::Cell<Option<&'a EvalStore>>,
    /// The tree of each text `$eval` has compiled, so that evaluating one
    /// text in a loop compiles and keeps it once.
    eval_cache: std::cell::RefCell<std::collections::HashMap<&'a str, &'a Ast>>,
}

impl<'a, 'env> Evaluator<'a, 'env> {
    pub fn new(
        arena: &'a Bump,
        env: &'env dyn Environment,
        chain_ast: Option<&'a Ast>,
        max_depth: usize,
        time_limit_ms: Option<u64>,
    ) -> Self {
        let scratch = EvalScratch::new(arena);
        let start_timestamp = env.timestamp();
        Self {
            arena,
            env,
            scratch,
            chain_ast,
            depth: std::cell::Cell::new(0),
            max_depth,
            time_limit_ms,
            memory_limit_bytes: None,
            stack_limit_bytes: None,
            max_nesting: usize::MAX,
            stack_base: stack_address(),
            start_timestamp,
            scope: std::cell::RefCell::new(ScopeStack::new(arena)),
            eval_store: std::cell::Cell::new(None),
            eval_cache: std::cell::RefCell::new(std::collections::HashMap::new()),
        }
    }

    /// Give `$eval` somewhere to keep the expressions it compiles. Without a
    /// store `$eval` fails.
    pub fn with_eval_store(self, store: &'a EvalStore) -> Self {
        self.eval_store.set(Some(store));
        self
    }

    /// Fail with [`Error::MemoryLimitExceeded`] once the values held in the
    /// arena take more than `limit_bytes`. `None` means no limit.
    pub fn with_memory_limit(mut self, limit_bytes: Option<usize>) -> Self {
        self.memory_limit_bytes = limit_bytes;
        self
    }

    /// Fail with [`Error::NestingLimitExceeded`] when an expression produces
    /// a value with more than `limit` levels of arrays and objects. `None`
    /// means no limit.
    ///
    /// Values are walked recursively when they are compared, serialized or
    /// converted, so a value nested without bound overflows the stack. A loop
    /// can build one without any deep recursion of its own.
    pub fn with_nesting_limit(mut self, limit: Option<usize>) -> Self {
        self.max_nesting = limit.unwrap_or(usize::MAX);
        self
    }

    /// Fail with [`Error::StackLimitExceeded`] once evaluation has used more
    /// than `limit_bytes` of native stack, measured from this call. `None`
    /// means no limit.
    ///
    /// The depth limit counts nesting, but how much stack a level takes
    /// depends on the build: an unoptimized build needs over ten times what
    /// an optimized one does. This limit bounds the stack itself, so deep
    /// recursion ends in an error and never in a stack overflow.
    pub fn with_stack_limit(mut self, limit_bytes: Option<usize>) -> Self {
        self.stack_limit_bytes = limit_bytes;
        self.stack_base = stack_address();
        self
    }

    /// Bind all built-in JSONata functions into the evaluator's scope.
    pub fn bind_natives(&self) {
        super::functions::bind_all_natives(&mut self.scope.borrow_mut(), self.arena);
    }

    /// Bind a variable in the evaluator's scope.
    pub fn bind(&self, name: &'a str, value: &'a Value<'a>) {
        self.scope.borrow_mut().bind(name, value);
    }

    // -- Sentinel helpers --

    #[inline]
    fn undefined(&self) -> &'a Value<'a> {
        self.scratch.undefined
    }

    #[inline]
    fn val_bool(&self, b: bool) -> &'a Value<'a> {
        if b {
            self.scratch.val_true
        } else {
            self.scratch.val_false
        }
    }

    // -- Resource limit checks --

    fn check_limits(&self, span: Span) -> Result<()> {
        if self.depth.get() > self.max_depth {
            return Err(Error::DepthLimitExceeded {
                limit: self.max_depth,
                span: Some(span),
            });
        }
        if let Some(limit) = self.time_limit_ms {
            if self.env.elapsed_millis(self.start_timestamp) >= limit {
                return Err(Error::TimeLimitExceeded { limit_ms: limit });
            }
        }
        if let Some(limit) = self.stack_limit_bytes {
            if self.stack_base.abs_diff(stack_address()) > limit {
                return Err(Error::StackLimitExceeded { limit_bytes: limit });
            }
        }
        if let Some(limit) = self.memory_limit_bytes {
            // Bytes handed out so far: what the arena has reserved, less the
            // unused tail of its current chunk. Both are O(1) to read.
            let reserved = self.arena.allocated_bytes();
            let in_use = reserved.saturating_sub(self.arena.chunk_capacity());
            if in_use > limit {
                return Err(Error::MemoryLimitExceeded { limit_bytes: limit });
            }
        }
        Ok(())
    }

    // -----------------------------------------------------------------------
    // Top-level evaluate
    // -----------------------------------------------------------------------

    /// Evaluate an expression against the input document.
    ///
    /// A top-level array is one input, not a sequence of inputs, so it is
    /// wrapped for a path to see it as a single item: `phone[0]` over an array
    /// of records gives the first phone of them all. `$` still gives the
    /// array itself.
    pub fn evaluate_input(&self, node: &'a Ast, input: &'a Value<'a>) -> Result<&'a Value<'a>> {
        let context = if input.is_array() {
            Value::wrap_in_array(self.arena, input, ArrayFlags::WRAPPED)
        } else {
            input
        };
        self.evaluate(node, context)
    }

    /// Evaluate one AST node against a context value.
    pub fn evaluate(&self, node: &'a Ast, input: &'a Value<'a>) -> Result<&'a Value<'a>> {
        self.depth.set(self.depth.get() + 1);
        let result = self
            .check_limits(node.span)
            .and_then(|()| self.evaluate_inner(node, input));
        self.depth.set(self.depth.get() - 1);

        let mut result = result?;

        // Checking every node's result keeps a value nested past the limit
        // from ever being built upon.
        if result.nesting() as usize > self.max_nesting {
            return Err(Error::NestingLimitExceeded {
                limit: self.max_nesting,
                span: Some(node.span),
            });
        }

        // Apply predicates
        if let Some(ref filters) = node.predicates {
            for filter in filters {
                if let AstKind::Filter(ref expr) = filter.kind {
                    result = self.evaluate_filter(expr, result)?;
                }
            }
        }

        // Grouping (`expr{key: value}`) on anything but a path, which groups
        // its own steps.
        if let Some((_, ref object)) = node.group_by {
            if !matches!(node.kind, AstKind::Path(..)) {
                result = self.evaluate_group_expression(node.span, object, result)?;
            }
        }

        // Sequence post-processing
        Ok(
            if result.has_flags(ArrayFlags::SEQUENCE) && !result.has_flags(ArrayFlags::TUPLE_STREAM)
            {
                if node.keep_array {
                    result = result.clone_array_with_flags(
                        self.arena,
                        result.get_flags() | ArrayFlags::SINGLETON,
                    );
                }
                if result.is_empty() {
                    self.undefined()
                } else if result.len() == 1 {
                    if result.has_flags(ArrayFlags::SINGLETON) {
                        result
                    } else {
                        result.get_member(0).unwrap_or_else(|| self.undefined())
                    }
                } else {
                    result
                }
            } else {
                result
            },
        )
    }

    fn evaluate_inner(&self, node: &'a Ast, input: &'a Value<'a>) -> Result<&'a Value<'a>> {
        match node.kind {
            AstKind::Null => Ok(Value::null(self.arena)),
            AstKind::Bool(b) => Ok(self.val_bool(b)),
            AstKind::String(ref s) => Ok(Value::string(self.arena, s)),
            AstKind::Number(n) => Ok(Value::number(self.arena, n)),
            #[cfg(feature = "bigdecimal")]
            AstKind::Decimal(ref n) => Ok(Value::decimal(self.arena, crate::decimal::parse(n)?)),
            AstKind::Regex(ref r) => Ok(self.arena.alloc(Value::Regex(r))),

            AstKind::Block(ref exprs) => self.evaluate_block(exprs, input),
            AstKind::Var(ref name) => self.evaluate_var(name, input),
            AstKind::Name(ref name) => Ok(self.fn_lookup_internal(input, name)),

            AstKind::Unary(ref op) => self.evaluate_unary(node, op, input),
            AstKind::Binary(ref op, ref lhs, ref rhs) => {
                self.evaluate_binary(node, op, lhs, rhs, input)
            }

            AstKind::Ternary {
                ref cond,
                ref truthy,
                ref falsy,
            } => self.evaluate_ternary(cond, truthy, falsy.as_deref(), input),

            AstKind::Path(ref steps) => self.evaluate_path(node, steps, input),

            AstKind::Lambda { .. } => {
                let env = self.scope.borrow().current();
                Ok(self.arena.alloc(Value::Lambda {
                    ast: node,
                    input,
                    env,
                }))
            }

            AstKind::Function {
                ref proc,
                ref args,
                is_partial,
                ..
            } => self.evaluate_function(input, proc, args, is_partial, None),

            AstKind::Wildcard => self.evaluate_wildcard(input),
            AstKind::Descendent => self.evaluate_descendants(input),
            // The step this `%` refers to bound its context under the label.
            AstKind::Parent(ref label) => Ok(self
                .scope
                .borrow()
                .lookup(label)
                .unwrap_or_else(|| self.undefined())),

            AstKind::Transform {
                ref pattern,
                ref update,
                ref delete,
            } => Ok(self.arena.alloc(Value::Transformer {
                pattern,
                update,
                delete: delete.as_deref(),
            })),

            AstKind::Empty => Ok(self.undefined()),

            AstKind::Filter(_)
            | AstKind::Sort(_)
            | AstKind::Index(_)
            | AstKind::GroupBy(_, _)
            | AstKind::OrderBy(_, _)
            | AstKind::PartialArg => Err(Error::UnsupportedNode(
                node.span,
                format!("{:?}", std::mem::discriminant(&node.kind)),
            )),
        }
    }

    // -----------------------------------------------------------------------
    // Block
    // -----------------------------------------------------------------------

    fn evaluate_block(&self, exprs: &'a [Ast], input: &'a Value<'a>) -> Result<&'a Value<'a>> {
        if exprs.is_empty() {
            return Ok(self.undefined());
        }
        self.scope.borrow_mut().push_scope();
        let mut result = self.undefined();
        for expr in exprs {
            result = self.evaluate(expr, input)?;
        }
        self.scope.borrow_mut().pop_scope();
        Ok(result)
    }

    // -----------------------------------------------------------------------
    // Var
    // -----------------------------------------------------------------------

    fn evaluate_var(&self, name: &str, input: &'a Value<'a>) -> Result<&'a Value<'a>> {
        if name.is_empty() {
            // $ — context reference
            if input.has_flags(ArrayFlags::WRAPPED) {
                Ok(input.get_member(0).unwrap_or_else(|| self.undefined()))
            } else {
                Ok(input)
            }
        } else if let Some(value) = self.scope.borrow().lookup(name) {
            Ok(value)
        } else {
            Ok(self.undefined())
        }
    }

    // -----------------------------------------------------------------------
    // Ternary
    // -----------------------------------------------------------------------

    fn evaluate_ternary(
        &self,
        cond: &'a Ast,
        truthy: &'a Ast,
        falsy: Option<&'a Ast>,
        input: &'a Value<'a>,
    ) -> Result<&'a Value<'a>> {
        let c = self.evaluate(cond, input)?;
        if c.is_truthy() {
            self.evaluate(truthy, input)
        } else if let Some(f) = falsy {
            self.evaluate(f, input)
        } else {
            Ok(self.undefined())
        }
    }

    // -----------------------------------------------------------------------
    // Unary operators
    // -----------------------------------------------------------------------

    fn evaluate_unary(
        &self,
        node: &'a Ast,
        op: &'a UnaryOp,
        input: &'a Value<'a>,
    ) -> Result<&'a Value<'a>> {
        match op {
            UnaryOp::Minus(ref value) => {
                let result = self.evaluate(value, input)?;
                match result {
                    Value::Undefined => Ok(self.undefined()),
                    #[cfg(feature = "bigdecimal")]
                    Value::Decimal(_) => {
                        Ok(Value::decimal(self.arena, -crate::decimal::number(result)?))
                    }
                    Value::Number(n) if result.is_valid_number()? => {
                        Ok(Value::number(self.arena, -*n))
                    }
                    _ => Err(Error::D1002NegatingNonNumeric(
                        node.span,
                        format!("{result:?}"),
                    )),
                }
            }
            UnaryOp::ArrayConstructor(ref items) => {
                let mut values = BumpVec::new_in(self.arena);
                for item in items {
                    let value = self.evaluate(item, input)?;
                    if matches!(item.kind, AstKind::Unary(UnaryOp::ArrayConstructor(..))) {
                        values.push(value);
                    } else {
                        fn_append_internal(&mut values, value);
                    }
                }
                let flags = if node.cons_array {
                    ArrayFlags::CONS
                } else {
                    ArrayFlags::empty()
                };
                Ok(Value::array_from(self.arena, values, flags))
            }
            UnaryOp::ObjectConstructor(ref object) => {
                self.evaluate_group_expression(node.span, object, input)
            }
        }
    }

    // -----------------------------------------------------------------------
    // Binary operators
    // -----------------------------------------------------------------------

    fn evaluate_binary(
        &self,
        node: &'a Ast,
        op: &BinaryOp,
        lhs_ast: &'a Ast,
        rhs_ast: &'a Ast,
        input: &'a Value<'a>,
    ) -> Result<&'a Value<'a>> {
        // Bind (:=) is special: lhs is a var name, not evaluated
        if *op == BinaryOp::Bind {
            if let AstKind::Var(ref name) = lhs_ast.kind {
                let rhs = self.evaluate(rhs_ast, input)?;
                let name = BumpString::from_str_in(name, self.arena);
                self.scope.borrow_mut().bind(name.into_bump_str(), rhs);
                return Ok(rhs);
            }
            return Err(Error::UnsupportedNode(
                node.span,
                "Bind with non-var LHS".into(),
            ));
        }

        // Evaluate LHS (rhs is lazy for short-circuit)
        let lhs = self.evaluate(lhs_ast, input)?;

        match op {
            // -- Arithmetic --
            BinaryOp::Add
            | BinaryOp::Subtract
            | BinaryOp::Multiply
            | BinaryOp::Divide
            | BinaryOp::Modulus => {
                let rhs = self.evaluate(rhs_ast, input)?;

                let l = if lhs.is_undefined() {
                    return Ok(self.undefined());
                } else if lhs.is_valid_number()? {
                    lhs
                } else {
                    return Err(Error::T2001LeftSideNotNumber(node.span, op.to_string()));
                };

                let r = if rhs.is_undefined() {
                    return Ok(self.undefined());
                } else if rhs.is_valid_number()? {
                    rhs
                } else {
                    return Err(Error::T2002RightSideNotNumber(node.span, op.to_string()));
                };

                #[cfg(feature = "bigdecimal")]
                {
                    let l = crate::decimal::number(lhs)?;
                    let r = crate::decimal::number(rhs)?;
                    if !matches!(op, BinaryOp::Divide | BinaryOp::Modulus) || r != 0 {
                        let result = match op {
                            BinaryOp::Add => &l + &r,
                            BinaryOp::Subtract => &l - &r,
                            BinaryOp::Multiply => &l * &r,
                            BinaryOp::Divide => &l / &r,
                            BinaryOp::Modulus => &l % &r,
                            _ => return Err(Error::D3137Error("Invalid decimal operator".into())),
                        };
                        return Ok(Value::decimal(self.arena, result));
                    }
                }
                let (l, r) = (l.as_f64(), r.as_f64());
                let result = match op {
                    BinaryOp::Add => l + r,
                    BinaryOp::Subtract => l - r,
                    BinaryOp::Multiply => l * r,
                    BinaryOp::Divide => l / r,
                    BinaryOp::Modulus => l % r,
                    _ => unreachable!(),
                };
                Ok(Value::number(self.arena, result))
            }

            // -- Comparison --
            BinaryOp::LessThan
            | BinaryOp::LessThanEqual
            | BinaryOp::GreaterThan
            | BinaryOp::GreaterThanEqual => {
                let rhs = self.evaluate(rhs_ast, input)?;

                // Check that both operands are number or string (or undefined).
                // If an operand is defined but not number/string, error T2010.
                if !lhs.is_undefined() && !lhs.is_number() && !lhs.is_string() {
                    return Err(Error::T2010BinaryOpTypes(node.span, op.to_string()));
                }
                if !rhs.is_undefined() && !rhs.is_number() && !rhs.is_string() {
                    return Err(Error::T2010BinaryOpTypes(node.span, op.to_string()));
                }

                if lhs.is_undefined() || rhs.is_undefined() {
                    return Ok(self.undefined());
                }

                if !((lhs.is_number() || lhs.is_string()) && (rhs.is_number() || rhs.is_string())) {
                    return Err(Error::T2010BinaryOpTypes(node.span, op.to_string()));
                }

                if lhs.is_number() && rhs.is_number() {
                    #[cfg(not(feature = "bigdecimal"))]
                    let (l, r) = (lhs.as_f64(), rhs.as_f64());
                    #[cfg(feature = "bigdecimal")]
                    let (l, r) = (crate::decimal::number(lhs)?, crate::decimal::number(rhs)?);
                    return Ok(self.val_bool(match op {
                        BinaryOp::LessThan => l < r,
                        BinaryOp::LessThanEqual => l <= r,
                        BinaryOp::GreaterThan => l > r,
                        BinaryOp::GreaterThanEqual => l >= r,
                        _ => unreachable!(),
                    }));
                }

                if let (Value::String(ref ls), Value::String(ref rs)) = (lhs, rhs) {
                    return Ok(self.val_bool(match op {
                        BinaryOp::LessThan => ls < rs,
                        BinaryOp::LessThanEqual => ls <= rs,
                        BinaryOp::GreaterThan => ls > rs,
                        BinaryOp::GreaterThanEqual => ls >= rs,
                        _ => unreachable!(),
                    }));
                }

                Err(Error::T2009BinaryOpMismatch(
                    node.span,
                    format!("{lhs:?}"),
                    format!("{rhs:?}"),
                    op.to_string(),
                ))
            }

            // -- Equality --
            BinaryOp::Equal | BinaryOp::NotEqual => {
                let rhs = self.evaluate(rhs_ast, input)?;
                if lhs.is_undefined() || rhs.is_undefined() {
                    return Ok(self.val_bool(false));
                }
                Ok(self.val_bool(match op {
                    BinaryOp::Equal => lhs == rhs,
                    BinaryOp::NotEqual => lhs != rhs,
                    _ => unreachable!(),
                }))
            }

            // -- Range (..) --
            BinaryOp::Range => {
                let rhs = self.evaluate(rhs_ast, input)?;

                if !lhs.is_undefined() && !lhs.is_integer() {
                    return Err(Error::T2003LeftSideNotInteger(node.span));
                }
                if !rhs.is_undefined() && !rhs.is_integer() {
                    return Err(Error::T2004RightSideNotInteger(node.span));
                }
                if lhs.is_undefined() || rhs.is_undefined() {
                    return Ok(self.undefined());
                }

                let l = lhs.as_isize();
                let r = rhs.as_isize();
                if l > r {
                    return Ok(self.undefined());
                }

                let size = r - l + 1;
                if size > 10_000_000 {
                    return Err(Error::D2014RangeOutOfBounds(node.span, size));
                }
                Ok(Value::range(self.arena, l, r))
            }

            // -- Concatenation (&) — simple stringify, no fn_string yet --
            BinaryOp::Concat => {
                let rhs = self.evaluate(rhs_ast, input)?;
                let mut buf = String::new();
                if !lhs.is_undefined() {
                    simple_stringify(lhs, &mut buf);
                }
                if !rhs.is_undefined() {
                    simple_stringify(rhs, &mut buf);
                }
                Ok(Value::string(self.arena, &buf))
            }

            // -- Boolean (short-circuit) --
            BinaryOp::And => {
                let lb = lhs.is_truthy();
                if !lb {
                    return Ok(self.val_bool(false));
                }
                let rhs = self.evaluate(rhs_ast, input)?;
                Ok(self.val_bool(rhs.is_truthy()))
            }
            BinaryOp::Or => {
                let lb = lhs.is_truthy();
                if lb {
                    return Ok(self.val_bool(true));
                }
                let rhs = self.evaluate(rhs_ast, input)?;
                Ok(self.val_bool(rhs.is_truthy()))
            }

            // -- In --
            BinaryOp::In => {
                let rhs = self.evaluate(rhs_ast, input)?;
                if lhs.is_undefined() || rhs.is_undefined() {
                    return Ok(self.val_bool(false));
                }
                let rhs = Value::wrap_in_array_if_needed(self.arena, rhs, ArrayFlags::empty());
                for item in rhs.members() {
                    if item == lhs {
                        return Ok(self.val_bool(true));
                    }
                }
                Ok(self.val_bool(false))
            }

            // -- Apply (~>) --
            BinaryOp::Apply => {
                if let AstKind::Function {
                    ref proc,
                    ref args,
                    is_partial: false,
                    ..
                } = rhs_ast.kind
                {
                    self.evaluate_function(input, proc, args, false, Some(lhs))
                } else {
                    let rhs = self.evaluate(rhs_ast, input)?;
                    // A regex is applicable too: it matches the left side.
                    if !rhs.is_function() && !matches!(rhs, Value::Regex(_)) {
                        return Err(Error::T2006RightSideNotFunction(rhs_ast.span));
                    }
                    if lhs.is_function() {
                        // Function chaining
                        if let Some(chain_ast) = self.chain_ast {
                            let chain = self.evaluate(chain_ast, self.undefined())?;
                            self.apply_function(lhs_ast.span, self.undefined(), chain, &[lhs, rhs])
                        } else {
                            self.apply_function(rhs_ast.span, self.undefined(), rhs, &[lhs])
                        }
                    } else {
                        self.apply_function(rhs_ast.span, self.undefined(), rhs, &[lhs])
                    }
                }
            }

            // -- Map (.) handled in Path, but can appear as binary --
            BinaryOp::Map | BinaryOp::FocusBind | BinaryOp::IndexBind | BinaryOp::Predicate => {
                // These are processed during AST post-processing into Path nodes.
                // If they appear here, treat as path with two steps.
                let steps = [lhs_ast, rhs_ast];
                self.evaluate_path_steps(node, steps.len(), |i| steps[i], input)
            }

            BinaryOp::Bind => {
                // Already handled above
                unreachable!()
            }
        }
    }

    // -----------------------------------------------------------------------
    // Path evaluation
    // -----------------------------------------------------------------------

    fn evaluate_path(
        &self,
        node: &'a Ast,
        steps: &'a [Ast],
        input: &'a Value<'a>,
    ) -> Result<&'a Value<'a>> {
        self.evaluate_path_steps(node, steps.len(), |i| &steps[i], input)
    }

    /// Evaluate a path whose `step_count` steps are fetched through `step_at`.
    ///
    /// Steps are borrowed from the compiled expression, never copied, so a
    /// lambda created inside a step can keep a reference to its own AST.
    fn evaluate_path_steps(
        &self,
        node: &'a Ast,
        step_count: usize,
        step_at: impl Fn(usize) -> &'a Ast,
        input: &'a Value<'a>,
    ) -> Result<&'a Value<'a>> {
        if step_count == 0 {
            return Ok(self.undefined());
        }

        let mut input: &'a Value<'a> =
            if input.is_array() && !matches!(step_at(0).kind, AstKind::Var(..)) {
                input
            } else {
                Value::wrap_in_array(self.arena, input, ArrayFlags::SEQUENCE)
            };

        let mut result: &'a Value<'a> = self.undefined();
        let mut is_tuple_stream = false;
        let mut tuple_bindings: &'a Value<'a> = self.undefined();

        for step_index in 0..step_count {
            let step = step_at(step_index);
            if step.tuple {
                is_tuple_stream = true;
            }

            if step_index == 0 && step.cons_array {
                result = self.evaluate(step, input)?;
            } else if is_tuple_stream {
                tuple_bindings = self.evaluate_tuple_step(step, input, tuple_bindings)?;
            } else {
                result = self.evaluate_step(step, input, step_index == step_count - 1)?;
            }

            if !is_tuple_stream
                && (result.is_undefined() || (result.is_array() && result.is_empty()))
            {
                break;
            }

            if !is_tuple_stream {
                input = result;
            }
        }

        if is_tuple_stream {
            if node.tuple {
                result = tuple_bindings;
            } else {
                let new_result = Value::array_with_capacity(
                    self.arena,
                    if tuple_bindings.is_array() {
                        tuple_bindings.len()
                    } else {
                        0
                    },
                    ArrayFlags::SEQUENCE,
                );
                if tuple_bindings.is_array() {
                    for binding in tuple_bindings.members() {
                        let at = binding.get_entry("@").unwrap_or_else(|| self.undefined());
                        new_result.push(at);
                    }
                }
                result = new_result;
            }
        }

        if node.keep_singleton_array && result.is_array() {
            let flags = result.get_flags();
            if flags.contains(ArrayFlags::CONS) && !flags.contains(ArrayFlags::SEQUENCE) {
                result = Value::wrap_in_array(
                    self.arena,
                    result,
                    flags | ArrayFlags::SEQUENCE | ArrayFlags::SINGLETON,
                );
            }
            result = result.clone_array_with_flags(self.arena, flags | ArrayFlags::SINGLETON);
        }

        if let Some((ref _group_span, ref object)) = node.group_by {
            self.evaluate_group_expression(
                node.span,
                object,
                if is_tuple_stream {
                    tuple_bindings
                } else {
                    result
                },
            )
        } else {
            Ok(result)
        }
    }

    fn evaluate_step(
        &self,
        step: &'a Ast,
        input: &'a Value<'a>,
        last_step: bool,
    ) -> Result<&'a Value<'a>> {
        // Sort step
        if let AstKind::Sort(ref sort_terms) = step.kind {
            let mut result = self.evaluate_sort(step.span, sort_terms, input)?;
            if let Some(ref stages) = step.stages {
                result = self.evaluate_stages(stages, result)?;
            }
            return Ok(result);
        }

        let mut results: Vec<&'a Value<'a>> = Vec::new();

        for (item_index, item) in input.members().enumerate() {
            if let Some(ref index_var) = step.index {
                let idx_name = BumpString::from_str_in(index_var, self.arena);
                self.scope.borrow_mut().bind(
                    idx_name.into_bump_str(),
                    Value::number(self.arena, item_index as f64),
                );
            }

            let mut item_result = self.evaluate(step, item)?;

            // Stages (filters) apply to each item's result, never to the
            // results of all items together.
            if let Some(ref stages) = step.stages {
                for stage in stages {
                    if let AstKind::Filter(ref expr) = stage.kind {
                        item_result = self.evaluate_filter(expr, item_result)?;
                    }
                }
            }

            if !item_result.is_undefined() {
                results.push(item_result);
            }
        }

        let result: &'a Value<'a> = if last_step
            && results.len() == 1
            && results[0].is_array()
            && !results[0].has_flags(ArrayFlags::SEQUENCE)
        {
            results.remove(0)
        } else {
            let result_seq =
                Value::array_with_capacity(self.arena, results.len(), ArrayFlags::SEQUENCE);
            for ri in results {
                if !ri.is_array() || ri.has_flags(ArrayFlags::CONS) {
                    result_seq.push(ri);
                } else {
                    for item in ri.members() {
                        result_seq.push(item);
                    }
                }
            }
            result_seq
        };

        Ok(result)
    }

    fn evaluate_tuple_step(
        &self,
        step: &'a Ast,
        input: &'a Value<'a>,
        tuple_bindings: &'a Value<'a>,
    ) -> Result<&'a Value<'a>> {
        // Sort within tuple stream
        if let AstKind::Sort(ref sort_terms) = step.kind {
            let mut result = if tuple_bindings.is_undefined() {
                let sorted = self.evaluate_sort(step.span, sort_terms, input)?;
                let arr = Value::array(self.arena, ArrayFlags::SEQUENCE | ArrayFlags::TUPLE_STREAM);
                for (idx, item) in sorted.members().enumerate() {
                    let tuple = Value::object(self.arena);
                    tuple.insert("@", item);
                    if let Some(ref index_var) = step.index {
                        tuple.insert(index_var, Value::number(self.arena, idx as f64));
                    }
                    arr.push(tuple);
                }
                &*arr
            } else {
                self.evaluate_sort(step.span, sort_terms, tuple_bindings)?
            };

            if let Some(ref stages) = step.stages {
                result = self.evaluate_stages(stages, result)?;
            }
            return Ok(result);
        }

        let tuple_bindings = if tuple_bindings.is_undefined() {
            let arr = Value::array_with_capacity(self.arena, input.len(), ArrayFlags::empty());
            for member in input.members() {
                let tuple = Value::object(self.arena);
                tuple.insert("@", member);
                arr.push(tuple);
            }
            &*arr
        } else {
            tuple_bindings
        };

        let result = Value::array(self.arena, ArrayFlags::SEQUENCE | ArrayFlags::TUPLE_STREAM);

        for tuple in tuple_bindings.members() {
            let context = tuple.get_entry("@").unwrap_or_else(|| self.undefined());

            // Restore tuple bindings into scope
            self.scope.borrow_mut().push_scope();
            if tuple.is_object() {
                for (key, value) in tuple.entries() {
                    let k = BumpString::from_str_in(key, self.arena);
                    self.scope.borrow_mut().bind(k.into_bump_str(), value);
                }
            }

            let mut binding_sequence = self.evaluate(step, context)?;
            self.scope.borrow_mut().pop_scope();

            if !binding_sequence.is_undefined() {
                binding_sequence = Value::wrap_in_array_if_needed(
                    self.arena,
                    binding_sequence,
                    ArrayFlags::empty(),
                );
                for (binding_index, binding) in binding_sequence.members().enumerate() {
                    let output_tuple = Value::object(self.arena);
                    if tuple.is_object() {
                        for (key, value) in tuple.entries() {
                            output_tuple.insert(key, value);
                        }
                    }
                    if binding_sequence.has_flags(ArrayFlags::TUPLE_STREAM) {
                        if binding.is_object() {
                            for (key, value) in binding.entries() {
                                output_tuple.insert(key, value);
                            }
                        }
                    } else {
                        if let Some(ref focus_var) = step.focus {
                            output_tuple.insert(focus_var, binding);
                            output_tuple.insert("@", context);
                        } else {
                            output_tuple.insert("@", binding);
                        }
                        if let Some(ref index_var) = step.index {
                            output_tuple
                                .insert(index_var, Value::number(self.arena, binding_index as f64));
                        }
                        // For each `%` that means this step's context.
                        for label in &step.ancestors {
                            output_tuple.insert(label, context);
                        }
                    }
                    result.push(output_tuple);
                }
            }
        }

        let mut result: &'a Value<'a> = result;
        if let Some(ref stages) = step.stages {
            result = self.evaluate_stages(stages, result)?;
        }

        Ok(result)
    }

    // -----------------------------------------------------------------------
    // Sort
    // -----------------------------------------------------------------------

    fn evaluate_sort(
        &self,
        span: Span,
        sort_terms: &'a SortTerms,
        input: &'a Value<'a>,
    ) -> Result<&'a Value<'a>> {
        if input.is_undefined() {
            return Ok(self.undefined());
        }

        if !input.is_array() || input.len() <= 1 {
            return Ok(Value::wrap_in_array_if_needed(
                self.arena,
                input,
                ArrayFlags::empty(),
            ));
        }

        let is_tuple_sort = input.has_flags(ArrayFlags::TUPLE_STREAM);
        let items: Vec<&'a Value<'a>> = input.members().collect();

        // Evaluate sort keys up-front for each item
        let mut keys: Vec<Vec<&'a Value<'a>>> = Vec::with_capacity(items.len());
        for item in &items {
            let mut item_keys = Vec::with_capacity(sort_terms.len());
            for (term, _) in sort_terms {
                let ctx = if is_tuple_sort {
                    item.get_entry("@").unwrap_or_else(|| self.undefined())
                } else {
                    item
                };

                if is_tuple_sort {
                    self.scope.borrow_mut().push_scope();
                    if item.is_object() {
                        for (k, v) in item.entries() {
                            let key = BumpString::from_str_in(k, self.arena);
                            self.scope.borrow_mut().bind(key.into_bump_str(), v);
                        }
                    }
                }

                let key = self.evaluate(term, ctx)?;

                if is_tuple_sort {
                    self.scope.borrow_mut().pop_scope();
                }

                item_keys.push(key);
            }
            keys.push(item_keys);
        }

        // Build indices and sort them
        let mut indices: Vec<usize> = (0..items.len()).collect();
        let mut sort_error: Option<Error> = None;

        indices.sort_by(|&a, &b| {
            if sort_error.is_some() {
                return std::cmp::Ordering::Equal;
            }
            for (term_idx, (_, descending)) in sort_terms.iter().enumerate() {
                let aa = keys[a][term_idx];
                let bb = keys[b][term_idx];

                if aa.is_undefined() && bb.is_undefined() {
                    continue;
                }
                if aa.is_undefined() {
                    return std::cmp::Ordering::Greater;
                }
                if bb.is_undefined() {
                    return std::cmp::Ordering::Less;
                }

                if !(aa.is_string() || aa.is_number()) || !(bb.is_string() || bb.is_number()) {
                    sort_error = Some(Error::T2008InvalidOrderBy(span));
                    return std::cmp::Ordering::Equal;
                }

                let ord = match (aa, bb) {
                    (Value::String(ref sa), Value::String(ref sb)) => sa.cmp(sb),
                    #[cfg(feature = "bigdecimal")]
                    (a, b) if a.is_number() && b.is_number() => {
                        match (crate::decimal::number(a), crate::decimal::number(b)) {
                            (Ok(a), Ok(b)) => a.cmp(&b),
                            (Err(e), _) | (_, Err(e)) => {
                                sort_error = Some(e);
                                std::cmp::Ordering::Equal
                            }
                        }
                    }
                    (Value::Number(na), Value::Number(nb)) => na.total_cmp(nb),
                    _ => {
                        sort_error = Some(Error::T2007CompareTypeMismatch(
                            span,
                            format!("{aa:?}"),
                            format!("{bb:?}"),
                        ));
                        std::cmp::Ordering::Equal
                    }
                };

                if ord != std::cmp::Ordering::Equal {
                    return if *descending { ord.reverse() } else { ord };
                }
            }
            std::cmp::Ordering::Equal
        });

        if let Some(err) = sort_error {
            return Err(err);
        }

        let result = Value::array_with_capacity(self.arena, items.len(), input.get_flags());
        for idx in indices {
            result.push(items[idx]);
        }
        Ok(result)
    }

    // -----------------------------------------------------------------------
    // Stages (filter / index)
    // -----------------------------------------------------------------------

    fn evaluate_stages(&self, stages: &'a [Ast], input: &'a Value<'a>) -> Result<&'a Value<'a>> {
        let mut result = input;
        for stage in stages {
            match stage.kind {
                AstKind::Filter(ref pred) => {
                    result = self.evaluate_filter(pred, result)?;
                }
                AstKind::Index(ref index_var) => {
                    if result.is_array() {
                        let new_result = Value::array_with_capacity(
                            self.arena,
                            result.len(),
                            result.get_flags(),
                        );
                        for (tuple_index, tuple) in result.members().enumerate() {
                            let new_tuple = if tuple.is_object() {
                                let nt = Value::object_with_capacity(self.arena, 8);
                                for (key, value) in tuple.entries() {
                                    nt.insert(key, value);
                                }
                                nt
                            } else {
                                Value::object(self.arena)
                            };
                            new_tuple
                                .insert(index_var, Value::number(self.arena, tuple_index as f64));
                            new_result.push(new_tuple);
                        }
                        result = new_result;
                    }
                }
                _ => {
                    return Err(Error::UnsupportedNode(
                        stage.span,
                        "Unexpected stage kind".into(),
                    ));
                }
            }
        }
        Ok(result)
    }

    // -----------------------------------------------------------------------
    // Filter
    // -----------------------------------------------------------------------

    fn evaluate_filter(&self, predicate: &'a Ast, input: &'a Value<'a>) -> Result<&'a Value<'a>> {
        let flags = if input.has_flags(ArrayFlags::TUPLE_STREAM) {
            ArrayFlags::SEQUENCE | ArrayFlags::TUPLE_STREAM
        } else {
            ArrayFlags::SEQUENCE
        };
        let result = Value::array(self.arena, flags);
        let input = Value::wrap_in_array_if_needed(self.arena, input, ArrayFlags::empty());

        let get_index = |n: f64, len: usize| -> usize {
            let mut idx = n.floor() as isize;
            if idx < 0 {
                idx += len as isize;
            }
            idx as usize
        };

        match predicate.kind {
            AstKind::Number(n) => {
                let index = get_index(n, input.len());
                if let Some(item) = input.get_member(index) {
                    if !item.is_undefined() {
                        if item.is_array() {
                            return Ok(item);
                        } else {
                            result.push(item);
                        }
                    }
                }
            }
            _ => {
                for (item_index, item) in input.members().enumerate() {
                    let mut index = if input.has_flags(ArrayFlags::TUPLE_STREAM) {
                        self.scope.borrow_mut().push_scope();
                        if item.is_object() {
                            for (key, value) in item.entries() {
                                let k = BumpString::from_str_in(key, self.arena);
                                self.scope.borrow_mut().bind(k.into_bump_str(), value);
                            }
                        }
                        let ctx = item.get_entry("@").unwrap_or_else(|| self.undefined());
                        let r = self.evaluate(predicate, ctx)?;
                        self.scope.borrow_mut().pop_scope();
                        r
                    } else {
                        self.evaluate(predicate, item)?
                    };

                    if index.is_valid_number()? {
                        index = Value::wrap_in_array(self.arena, index, ArrayFlags::empty());
                    }

                    if is_array_of_valid_numbers(index)? {
                        for v in index.members() {
                            let i = get_index(v.as_f64(), input.len());
                            if i == item_index {
                                result.push(item);
                            }
                        }
                    } else if index.is_truthy() {
                        result.push(item);
                    }
                }
            }
        }

        Ok(result)
    }

    // -----------------------------------------------------------------------
    // Group expression (object constructors)
    // -----------------------------------------------------------------------

    fn evaluate_group_expression(
        &self,
        span: Span,
        object: &'a [(Ast, Ast)],
        input: &'a Value<'a>,
    ) -> Result<&'a Value<'a>> {
        let is_tuple_stream = input.has_flags(ArrayFlags::TUPLE_STREAM);

        if is_tuple_stream {
            return self.evaluate_group_expression_tuple(span, object, input);
        }

        // Non-tuple-stream path (original logic)
        struct Group<'a> {
            key: String,
            pair_index: usize,
            first: &'a Value<'a>,
            /// All items, once there is more than one. They are added in
            /// place: copying the group for each item would take memory, which
            /// the arena never gives back, in the square of its size.
            all: Option<BumpVec<'a, &'a Value<'a>>>,
        }

        /// Up to this many groups, comparing keys one by one is quicker than
        /// a map. Most object constructors have fewer.
        const FEW: usize = 16;

        // In order of first appearance, and where each key is in that order
        // once there are more than a few.
        let mut groups: Vec<Group<'a>> = Vec::new();
        let mut places: HashMap<String, usize> = HashMap::new();

        let input = if input.is_array() && input.is_empty() {
            let arr = Value::array_with_capacity(self.arena, 1, input.get_flags());
            arr.push(self.undefined());
            &*arr
        } else if !input.is_array() {
            let wrapped = Value::array_with_capacity(self.arena, 1, ArrayFlags::SEQUENCE);
            wrapped.push(input);
            &*wrapped
        } else {
            input
        };

        for item in input.members() {
            for (index, (key_ast, _val_ast)) in object.iter().enumerate() {
                let key = self.evaluate(key_ast, item)?;
                if key.is_undefined() {
                    // An item without the key belongs to no group.
                    continue;
                }
                if !key.is_string() {
                    return Err(Error::T1003NonStringKey(span, format!("{key:?}")));
                }
                let key = key.as_str();

                let place = if groups.len() <= FEW {
                    groups.iter().position(|g| g.key == key.as_ref())
                } else {
                    places.get(key.as_ref()).copied()
                };
                if let Some(place) = place {
                    let group = &mut groups[place];
                    if group.pair_index != index {
                        return Err(Error::D1009MultipleKeys(span, key.to_string()));
                    }
                    let first = group.first;
                    let all = group.all.get_or_insert_with(|| {
                        let mut all = BumpVec::new_in(self.arena);
                        fn_append_internal(&mut all, first);
                        all
                    });
                    fn_append_internal(all, item);
                } else {
                    if groups.len() == FEW {
                        places.extend(groups.iter().enumerate().map(|(i, g)| (g.key.clone(), i)));
                    }
                    if groups.len() >= FEW {
                        places.insert(key.to_string(), groups.len());
                    }
                    groups.push(Group {
                        key: key.to_string(),
                        pair_index: index,
                        first: item,
                        all: None,
                    });
                }
            }
        }

        let result = Value::object(self.arena);
        for group in groups {
            let data = match group.all {
                Some(all) => Value::array_from(self.arena, all, ArrayFlags::empty()),
                None => group.first,
            };
            let value = self.evaluate(&object[group.pair_index].1, data)?;
            if !value.is_undefined() {
                result.insert(&group.key, value);
            }
        }

        Ok(result)
    }

    /// Group expression for tuple streams: evaluate with tuple bindings in scope.
    fn evaluate_group_expression_tuple(
        &self,
        span: Span,
        object: &'a [(Ast, Ast)],
        input: &'a Value<'a>,
    ) -> Result<&'a Value<'a>> {
        // Each item in input is a tuple object with "@", "$e", "$c", etc.
        // We group by key (evaluated with tuple bindings in scope),
        // then for each group, evaluate the value for EACH contributing tuple
        // and collect the results.

        // groups: key -> (pair_index, vec of tuples)
        struct Group<'a> {
            key: String,
            pair_index: usize,
            tuples: Vec<&'a Value<'a>>,
        }

        // In order of first appearance, and where each key is in that order.
        let mut groups: Vec<Group<'a>> = Vec::new();
        let mut places: HashMap<String, usize> = HashMap::new();

        for item in input.members() {
            let context = if item.is_object() {
                self.scope.borrow_mut().push_scope();
                for (key, value) in item.entries() {
                    let k = BumpString::from_str_in(key, self.arena);
                    self.scope.borrow_mut().bind(k.into_bump_str(), value);
                }
                item.get_entry("@").unwrap_or_else(|| self.undefined())
            } else {
                item
            };

            for (index, (key_ast, _)) in object.iter().enumerate() {
                let key = self.evaluate(key_ast, context)?;
                if key.is_undefined() {
                    continue;
                }
                if !key.is_string() {
                    if item.is_object() {
                        self.scope.borrow_mut().pop_scope();
                    }
                    return Err(Error::T1003NonStringKey(span, format!("{key:?}")));
                }
                let key_str = key.as_str().to_string();

                if let Some(&place) = places.get(&key_str) {
                    let group = &mut groups[place];
                    if group.pair_index != index {
                        if item.is_object() {
                            self.scope.borrow_mut().pop_scope();
                        }
                        return Err(Error::D1009MultipleKeys(span, key_str));
                    }
                    group.tuples.push(item);
                } else {
                    places.insert(key_str.clone(), groups.len());
                    groups.push(Group {
                        key: key_str,
                        pair_index: index,
                        tuples: vec![item],
                    });
                }
            }

            if item.is_object() {
                self.scope.borrow_mut().pop_scope();
            }
        }

        let result = Value::object(self.arena);
        for group in &groups {
            // Build a "reduce" tuple: merge all tuple bindings into arrays
            // For each binding key (except "@"), collect all values into an array.
            // For "@", collect all context values into an array.
            let reduce_tuple = Value::object(self.arena);
            let mut at_values = BumpVec::new_in(self.arena);

            // Collect all binding keys across all tuples
            let mut binding_keys: Vec<String> = Vec::new();
            for tuple in &group.tuples {
                if tuple.is_object() {
                    for (key, _) in tuple.entries() {
                        if key != "@" && !binding_keys.iter().any(|k| k == key) {
                            binding_keys.push(key.to_string());
                        }
                    }
                }
            }

            for tuple in &group.tuples {
                if let Some(at) = tuple.get_entry("@") {
                    at_values.push(at);
                }
            }

            // For each binding key, collect values from all tuples
            for bk in &binding_keys {
                let mut bk_values = BumpVec::new_in(self.arena);
                for tuple in &group.tuples {
                    if let Some(v) = tuple.get_entry(bk) {
                        bk_values.push(v);
                    }
                }
                let arr_val = if bk_values.len() == 1 {
                    bk_values[0]
                } else {
                    Value::array_from(self.arena, bk_values, ArrayFlags::SEQUENCE) as &Value
                };
                reduce_tuple.insert(bk, arr_val);
            }

            // Set "@" to the array of context values
            let at_val: &'a Value<'a> = if at_values.len() == 1 {
                at_values[0]
            } else {
                Value::array_from(self.arena, at_values, ArrayFlags::SEQUENCE)
            };
            reduce_tuple.insert("@", at_val);

            // Push bindings from the reduce tuple into scope
            self.scope.borrow_mut().push_scope();
            for (key, value) in reduce_tuple.entries() {
                if key != "@" {
                    let k = BumpString::from_str_in(key, self.arena);
                    self.scope.borrow_mut().bind(k.into_bump_str(), value);
                }
            }

            let val = self.evaluate(&object[group.pair_index].1, at_val)?;
            self.scope.borrow_mut().pop_scope();

            if !val.is_undefined() {
                result.insert(&group.key, val);
            }
        }

        Ok(result)
    }

    // -----------------------------------------------------------------------
    // Wildcard (*)
    // -----------------------------------------------------------------------

    fn evaluate_wildcard(&self, input: &'a Value<'a>) -> Result<&'a Value<'a>> {
        let mut values = BumpVec::new_in(self.arena);

        let input = if input.is_array() && input.has_flags(ArrayFlags::WRAPPED) && !input.is_empty()
        {
            input.get_member(0).unwrap_or_else(|| self.undefined())
        } else {
            input
        };

        // Every value of an object, or every item of an array; arrays among
        // them are flattened into the result.
        let mut take = |value: &'a Value<'a>| {
            if value.is_array() {
                let flat = value.flatten(self.arena);
                fn_append_internal(&mut values, flat);
            } else {
                values.push(value);
            }
        };
        if input.is_object() {
            for (_key, value) in input.entries() {
                take(value);
            }
        } else if input.is_array() {
            for value in input.members() {
                take(value);
            }
        }

        Ok(Value::array_from(self.arena, values, ArrayFlags::SEQUENCE))
    }

    // -----------------------------------------------------------------------
    // Descendants (**)
    // -----------------------------------------------------------------------

    fn evaluate_descendants(&self, input: &'a Value<'a>) -> Result<&'a Value<'a>> {
        if input.is_undefined() {
            return Ok(self.undefined());
        }
        let mut collected = BumpVec::new_in(self.arena);
        Self::recurse_descendants_into(input, &mut collected);

        if collected.len() == 1 {
            Ok(collected[0])
        } else {
            Ok(Value::array_from(
                self.arena,
                collected,
                ArrayFlags::SEQUENCE,
            ))
        }
    }

    fn recurse_descendants_into(input: &'a Value<'a>, out: &mut BumpVec<'a, &'a Value<'a>>) {
        if !input.is_array() {
            out.push(input);
        }

        if input.is_array() {
            for member in input.members() {
                Self::recurse_descendants_into(member, out);
            }
        } else if input.is_object() {
            for (_key, value) in input.entries() {
                Self::recurse_descendants_into(value, out);
            }
        }
    }

    // -----------------------------------------------------------------------
    // Function evaluation
    // -----------------------------------------------------------------------

    fn evaluate_function(
        &self,
        input: &'a Value<'a>,
        proc_ast: &'a Ast,
        args: &'a [Ast],
        is_partial: bool,
        context: Option<&'a Value<'a>>,
    ) -> Result<&'a Value<'a>> {
        if is_partial {
            return self.evaluate_partial(input, proc_ast, args);
        }

        let evaluated_proc = self.evaluate(proc_ast, input)?;

        // Help user if they forgot '$'
        if evaluated_proc.is_undefined() {
            if let AstKind::Path(ref steps) = proc_ast.kind {
                if let Some(first) = steps.first() {
                    if let AstKind::Name(ref name) = first.kind {
                        if self.scope.borrow().lookup(name).is_some() {
                            return Err(Error::T1005InvokedNonFunctionSuggest(
                                proc_ast.span,
                                name.clone(),
                            ));
                        }
                    }
                }
            }
        }

        let mut evaluated_args: Vec<&'a Value<'a>> = Vec::with_capacity(args.len() + 1);
        if let Some(ctx) = context {
            evaluated_args.push(ctx);
        }
        for arg in args {
            let val = self.evaluate(arg, input)?;
            evaluated_args.push(val);
        }

        self.apply_function(proc_ast.span, input, evaluated_proc, &evaluated_args)
    }

    /// Partial application: `$f(?, 2)` yields a function that takes the
    /// arguments marked `?` and calls `$f` with them filled in.
    fn evaluate_partial(
        &self,
        input: &'a Value<'a>,
        proc_ast: &'a Ast,
        args: &'a [Ast],
    ) -> Result<&'a Value<'a>> {
        let mut bound = BumpVec::with_capacity_in(args.len(), self.arena);
        for arg in args {
            bound.push(match arg.kind {
                AstKind::PartialArg => None,
                _ => Some(self.evaluate(arg, input)?),
            });
        }

        let func = self.evaluate(proc_ast, input)?;
        if !func.is_function() {
            // Help the user who wrote `substring(?, 0)` for `$substring(?, 0)`
            let name = match proc_ast.kind {
                AstKind::Name(ref name) => Some(name),
                AstKind::Path(ref steps) => match steps.first().map(|step| &step.kind) {
                    Some(AstKind::Name(name)) => Some(name),
                    _ => None,
                },
                _ => None,
            };
            if let Some(name) = name {
                if func.is_undefined() && self.scope.borrow().lookup(name).is_some() {
                    return Err(Error::T1007PartialApplyNonFunctionSuggest(
                        proc_ast.span,
                        name.clone(),
                    ));
                }
            }
            return Err(Error::T1008PartialApplyNonFunction(proc_ast.span));
        }

        Ok(self.arena.alloc(Value::Partial { func, args: bound }))
    }

    /// `$eval(text [, context])`: compile `text` and evaluate it, against
    /// `context` when given and otherwise against the current context value,
    /// with the variables in scope at the call.
    fn evaluate_text(
        &self,
        span: Span,
        input: &'a Value<'a>,
        args: &[&'a Value<'a>],
    ) -> Result<&'a Value<'a>> {
        let text = match args.first() {
            None | Some(Value::Undefined) => return Ok(self.undefined()),
            Some(Value::String(text)) => text.as_str(),
            Some(_) => return Err(Error::T0410ArgumentNotValid(span, 1, "eval".to_string())),
        };

        let cached = self.eval_cache.borrow().get(text).copied();
        let ast = match cached {
            Some(ast) => ast,
            None => {
                let Some(store) = self.eval_store.get() else {
                    return Err(Error::UnsupportedNode(
                        span,
                        "$eval, in an evaluator without an EvalStore".to_string(),
                    ));
                };
                let parsed = crate::parser::parse(text)
                    .map_err(|error| Error::D3120EvalSyntax(span, error.to_string()))?;
                let (ast, last) = store.keep(parsed);
                self.eval_store.set(Some(last));
                let text: &'a str = self.arena.alloc_str(text);
                self.eval_cache.borrow_mut().insert(text, ast);
                ast
            }
        };

        let result = match args.get(1) {
            Some(context) if !context.is_undefined() => self.evaluate_input(ast, context),
            _ => self.evaluate(ast, input),
        };
        result.map_err(|error| match error {
            // Running out of a resource is not a fault of the text.
            Error::DepthLimitExceeded { .. }
            | Error::TimeLimitExceeded { .. }
            | Error::MemoryLimitExceeded { .. }
            | Error::StackLimitExceeded { .. }
            | Error::NestingLimitExceeded { .. } => error,
            other => Error::D3121EvalFailed(span, other.to_string()),
        })
    }

    /// Check the arguments of a call against the function's signature and
    /// give the arguments it should receive: see [`signature::validate`].
    fn check_signature<'args>(
        &self,
        span: Span,
        name: &str,
        params: &[signature::Param],
        args: &'args [&'a Value<'a>],
        input: &'a Value<'a>,
    ) -> Result<std::borrow::Cow<'args, [&'a Value<'a>]>> {
        // A path sees a top-level array through a wrapper; a function gets
        // the array itself.
        let context = if input.has_flags(ArrayFlags::WRAPPED) {
            input.get_member(0).unwrap_or(input)
        } else {
            input
        };
        signature::validate(params, args, context, self.arena).map_err(|mismatch| {
            let name = name.to_string();
            match mismatch {
                Mismatch::Argument(index) => Error::T0410ArgumentNotValid(span, index, name),
                Mismatch::Context(index) => Error::T0411ContextNotValid(span, index, name),
                Mismatch::ArrayItems(index, items) => {
                    Error::T0412ArgumentMustBeArrayOfType(span, index, name, items.to_string())
                }
            }
        })
    }

    fn trampoline(&self, mut result: &'a Value<'a>, input: &'a Value<'a>) -> Result<&'a Value<'a>> {
        while let Value::Lambda {
            ast,
            input: lambda_input,
            env,
        } = *result
        {
            if let AstKind::Lambda {
                ref body,
                thunk: true,
                ..
            } = ast.kind
            {
                if let AstKind::Function {
                    ref proc, ref args, ..
                } = body.kind
                {
                    // The pending call is evaluated in the scope it was
                    // written in, which is left again whatever the outcome.
                    let previous = self.scope.borrow_mut().enter(env);
                    let pending = (|| {
                        let next = self.evaluate(proc, lambda_input)?;
                        let mut evaluated_args = Vec::with_capacity(args.len());
                        for arg in args {
                            evaluated_args.push(self.evaluate(arg, lambda_input)?);
                        }
                        Ok((next, evaluated_args))
                    })();
                    self.scope.borrow_mut().leave(previous);
                    let (next, evaluated_args) = pending?;

                    result = self.apply_once(proc.span, input, next, &evaluated_args)?;
                } else {
                    break;
                }
            } else {
                break;
            }
        }
        Ok(result)
    }

    /// Call a function value and run any tail calls it ends in.
    pub fn apply_function(
        &self,
        span: Span,
        input: &'a Value<'a>,
        proc: &'a Value<'a>,
        args: &[&'a Value<'a>],
    ) -> Result<&'a Value<'a>> {
        let result = self.apply_once(span, input, proc, args)?;
        self.trampoline(result, input)
    }

    /// Call a function value once. A lambda that ends in a tail call returns
    /// that call as a thunk, unevaluated, for [`Self::trampoline`] to run in a
    /// loop. Running it here instead would nest one native stack frame per
    /// tail call, and unbounded tail recursion would overflow the stack.
    fn apply_once(
        &self,
        span: Span,
        input: &'a Value<'a>,
        proc: &'a Value<'a>,
        args: &[&'a Value<'a>],
    ) -> Result<&'a Value<'a>> {
        match proc {
            Value::Lambda {
                ast,
                input: lambda_input,
                env,
            } => {
                if let AstKind::Lambda {
                    ref body,
                    args: ref param_names,
                    ref signature,
                    ref name,
                    ..
                } = ast.kind
                {
                    let checked;
                    let args = match signature {
                        Some(params) => {
                            checked = self.check_signature(span, name, params, args, input)?;
                            &checked[..]
                        }
                        None => args,
                    };
                    // The body runs in a new scope inside the one the lambda
                    // was created in, not inside the caller's.
                    let previous = {
                        let mut scope = self.scope.borrow_mut();
                        let previous = scope.enter(env);
                        for (i, param) in param_names.iter().enumerate() {
                            if let AstKind::Var(ref name) = param.kind {
                                let val = args.get(i).copied().unwrap_or_else(|| self.undefined());
                                scope.bind(name, val);
                            }
                        }
                        previous
                    };
                    let result = self.evaluate(body, lambda_input);
                    self.scope.borrow_mut().leave(previous);
                    result
                } else {
                    Err(Error::T1006InvokedNonFunction(span))
                }
            }
            Value::NativeFn {
                name,
                ref func,
                signature,
                ..
            } => {
                let checked;
                let args = match signature {
                    Some(signature) => {
                        checked =
                            self.check_signature(span, name, signature.params(), args, input)?;
                        &checked[..]
                    }
                    None => args,
                };
                // Handle environment-dependent functions that need access to
                // self.env, which is not available in FnContext.
                match *name {
                    "now" => {
                        // $now(picture?, timezone?)
                        if args.is_empty() {
                            return Ok(Value::string(self.arena, &self.env.now_iso()));
                        }
                        // With picture/timezone args, format from millis
                        let millis_val = Value::number(self.arena, self.env.now_millis() as f64);
                        let mut from_millis_args: Vec<&'a Value<'a>> =
                            Vec::with_capacity(args.len() + 1);
                        from_millis_args.push(millis_val);
                        from_millis_args.extend_from_slice(args);
                        // Look up $fromMillis and call it
                        if let Some(fm) = self.scope.borrow().lookup("fromMillis") {
                            return self.apply_function(span, input, fm, &from_millis_args);
                        }
                        return Ok(Value::string(self.arena, &self.env.now_iso()));
                    }
                    "millis" => {
                        return Ok(Value::number(self.arena, self.env.now_millis() as f64));
                    }
                    "random" => {
                        return Ok(Value::number(self.arena, self.env.random_f64()));
                    }
                    "eval" => return self.evaluate_text(span, input, args),
                    "uuid" => {
                        return Ok(Value::string(self.arena, &self.env.random_uuid()));
                    }
                    _ => {}
                }

                // The scope lives inside self.scope (RefCell), so nested
                // native-fn calls simply borrow it as needed -- no conflict.
                let apply_fn = |span: Span,
                                input: &'a Value<'a>,
                                proc: &'a Value<'a>,
                                args: &[&'a Value<'a>]|
                 -> Result<&'a Value<'a>> {
                    self.apply_function(span, input, proc, args)
                };
                // A function that defaults to the context value must see the
                // top-level array itself, not the wrapper around it.
                let input = if input.has_flags(ArrayFlags::WRAPPED) {
                    input.get_member(0).unwrap_or_else(|| self.undefined())
                } else {
                    input
                };
                let context = FnContext {
                    name,
                    char_index: span.start,
                    input,
                    arena: self.arena,
                    apply_fn: &apply_fn,
                };
                // A built-in that calls back into the expression (`$map`,
                // `$reduce`, `$sort`...) nests native frames that no AST node
                // accounts for. Count it, so recursion through callbacks meets
                // the depth limit like any other.
                self.depth.set(self.depth.get() + 1);
                let result = self.check_limits(span).and_then(|()| func(context, args));
                self.depth.set(self.depth.get() - 1);
                result
            }
            Value::Transformer {
                pattern,
                update,
                delete,
            } => {
                let input = args.first().copied().unwrap_or_else(|| self.undefined());
                self.apply_transformer(input, pattern, update, *delete)
            }
            Value::Regex(regex) => {
                // A regex applied to a string gives its first match, or
                // nothing when the string does not match.
                let Some(Value::String(text)) = args.first().copied() else {
                    return Ok(self.undefined());
                };
                let Some(found) = regex.get_regex().find(text) else {
                    return Ok(self.undefined());
                };
                let groups = Value::array(self.arena, ArrayFlags::empty());
                for capture in &found.captures {
                    groups.push(match capture {
                        Some(range) => Value::string(self.arena, &text[range.start..range.end]),
                        None => Value::null(self.arena),
                    });
                }
                let result = Value::object(self.arena);
                result.insert(
                    "match",
                    Value::string(self.arena, &text[found.start()..found.end()]),
                );
                result.insert("start", Value::number(self.arena, found.start() as f64));
                result.insert("end", Value::number(self.arena, found.end() as f64));
                result.insert("groups", groups);
                Ok(result)
            }
            Value::Partial { func, args: bound } => {
                // Placeholders take the supplied arguments in order; a
                // placeholder with no argument left is undefined.
                let mut supplied = args.iter().copied();
                let full: Vec<&'a Value<'a>> = bound
                    .iter()
                    .map(|slot| {
                        slot.unwrap_or_else(|| supplied.next().unwrap_or_else(|| self.undefined()))
                    })
                    .collect();
                // A partial of a partial of a partial... unwinds one native
                // frame per layer without evaluating any node, so it counts
                // as a level and meets the limits here.
                self.depth.set(self.depth.get() + 1);
                let result = self
                    .check_limits(span)
                    .and_then(|()| self.apply_once(span, input, func, &full));
                self.depth.set(self.depth.get() - 1);
                result
            }
            _ => Err(Error::T1006InvokedNonFunction(span)),
        }
    }

    // -----------------------------------------------------------------------
    // Transform — clone-and-rebuild, NO in-place mutation
    // -----------------------------------------------------------------------

    fn apply_transformer(
        &self,
        input: &'a Value<'a>,
        pattern_ast: &'a Ast,
        update_ast: &'a Ast,
        delete_ast: Option<&'a Ast>,
    ) -> Result<&'a Value<'a>> {
        if input.is_undefined() {
            return Ok(self.undefined());
        }

        if !input.is_object() && !input.is_array() {
            return Err(Error::T0410ArgumentNotValid(
                pattern_ast.span,
                1,
                "undefined".to_string(),
            ));
        }

        // Step 1: Deep clone the input into the arena
        let cloned: &'a Value<'a> = input.clone_in(self.arena);

        // Step 2: Evaluate the pattern against the clone to find matches
        let wrapped = Value::wrap_in_array(self.arena, cloned, ArrayFlags::empty());
        let matches = self.evaluate(pattern_ast, wrapped)?;

        if matches.is_undefined() {
            return Ok(cloned);
        }

        let matches = Value::wrap_in_array_if_needed(self.arena, matches, ArrayFlags::empty());

        // Step 3: For each match, compute update+delete and store by pointer
        let mut updates: Vec<TransformUpdate<'a>> = Vec::new();

        for m in matches.members() {
            let ptr = m as *const Value<'a>;
            let update = self.evaluate(update_ast, m)?;
            let mut update_val = None;
            let mut delete_keys = None;

            if !update.is_undefined() {
                if !update.is_object() {
                    return Err(Error::T2011UpdateNotObject(
                        update_ast.span,
                        format!("{update:?}"),
                    ));
                }
                update_val = Some(update);
            }

            if let Some(del_ast) = delete_ast {
                let deletions = self.evaluate(del_ast, m)?;
                if !deletions.is_undefined() {
                    let deletions =
                        Value::wrap_in_array_if_needed(self.arena, deletions, ArrayFlags::empty());
                    let mut keys = Vec::new();
                    for deletion in deletions.members() {
                        if !deletion.is_string() {
                            return Err(Error::T2012DeleteNotStrings(
                                del_ast.span,
                                format!("{deletions:?}"),
                            ));
                        }
                        keys.push(deletion.as_str());
                    }
                    delete_keys = Some(keys);
                }
            }

            updates.push((ptr, update_val, delete_keys));
        }

        // Step 4: Walk the cloned tree, rebuilding nodes that match
        let result = self.transform_walk(cloned, &updates);
        Ok(result)
    }

    /// Recursively walk a value tree and replace matched nodes with updated copies.
    fn transform_walk(
        &self,
        node: &'a Value<'a>,
        updates: &[TransformUpdate<'a>],
    ) -> &'a Value<'a> {
        let ptr = node as *const Value<'a>;

        // Check if this node is a match target
        if let Some((_, ref update_val, ref delete_keys)) =
            updates.iter().find(|(p, _, _)| *p == ptr)
        {
            if node.is_object() {
                let new_obj = Value::object_with_capacity(self.arena, 8);
                for (k, v) in node.entries() {
                    // Recurse into child values
                    let new_v = self.transform_walk(v, updates);
                    new_obj.insert(k, new_v);
                }
                // Apply update fields
                if let Some(upd) = update_val {
                    for (k, v) in upd.entries() {
                        new_obj.insert(k, v);
                    }
                }
                // Apply deletions
                if let Some(keys) = delete_keys {
                    for key in keys {
                        new_obj.remove_entry(key);
                    }
                }
                return new_obj;
            }
        }

        // Not a match target — recurse into children
        match node {
            Value::Object(ref map) => {
                let new_obj = Value::object_with_capacity(self.arena, map.len());
                for (k, v) in map.iter() {
                    let new_v = self.transform_walk(v, updates);
                    new_obj.insert(k, new_v);
                }
                new_obj
            }
            Value::Array(ref arr, flags) => {
                let new_arr = Value::array_with_capacity(self.arena, arr.len(), *flags);
                for item in arr.iter() {
                    let new_item = self.transform_walk(item, updates);
                    new_arr.push(new_item);
                }
                new_arr
            }
            // Leaf values are returned as-is
            _ => node,
        }
    }

    // -----------------------------------------------------------------------
    // Name lookup (field access)
    // -----------------------------------------------------------------------

    fn fn_lookup_internal(&self, input: &'a Value<'a>, key: &str) -> &'a Value<'a> {
        match input {
            Value::Array(..) => {
                let result = Value::array(self.arena, ArrayFlags::SEQUENCE);
                for item in input.members() {
                    let res = self.fn_lookup_internal(item, key);
                    match res {
                        Value::Undefined => {}
                        Value::Array(..) => {
                            for sub in res.members() {
                                result.push(sub);
                            }
                        }
                        _ => result.push(res),
                    }
                }
                result
            }
            Value::Object(..) => input.get_entry(key).unwrap_or_else(|| self.undefined()),
            _ => self.undefined(),
        }
    }
}

// ---------------------------------------------------------------------------
// Free functions
// ---------------------------------------------------------------------------

/// Append a value's members (or the value itself) into a bump vector.
pub fn fn_append_internal<'a>(values: &mut BumpVec<'a, &'a Value<'a>>, value: &'a Value<'a>) {
    if value.is_undefined() {
        return;
    }
    match value {
        Value::Array(ref a, _) => values.extend_from_slice(a),
        Value::Range(_) => values.extend(value.members()),
        _ => values.push(value),
    }
}

/// Check if a value is an array of valid numbers.
fn is_array_of_valid_numbers(value: &Value<'_>) -> Result<bool> {
    match value {
        Value::Array(ref a, _) => {
            for member in a.iter() {
                if !member.is_valid_number()? {
                    return Ok(false);
                }
            }
            Ok(true)
        }
        _ => Ok(false),
    }
}

/// Simple stringify for concatenation. Full `$string()` comes in Phase 4.
fn simple_stringify<'a>(value: &'a Value<'a>, buf: &mut String) {
    match value {
        Value::Undefined => {}
        Value::Null => buf.push_str("null"),
        Value::Bool(b) => buf.push_str(if *b { "true" } else { "false" }),
        #[cfg(feature = "bigdecimal")]
        Value::Decimal(n) => buf.push_str(n),
        Value::Number(n) => {
            if n.is_nan() || n.is_infinite() {
                buf.push_str("null");
            } else {
                // Use the same formatting as Value serialization for consistency
                buf.push_str(&value.serialize(false));
            }
        }
        Value::String(ref s) => buf.push_str(s.as_str()),
        Value::Array(..) | Value::Range(..) => {
            // JSONata concatenation: arrays are serialized as JSON arrays
            buf.push_str(&value.serialize(false));
        }
        Value::Object(..) => {
            // JSONata $string on objects produces JSON
            buf.push_str(&value.serialize(false));
        }
        Value::Regex(_) => {}
        Value::Lambda { .. }
        | Value::NativeFn { .. }
        | Value::Transformer { .. }
        | Value::Partial { .. } => {
            buf.push_str("");
        }
    }
}

// ---------------------------------------------------------------------------
// Tests
// ---------------------------------------------------------------------------

#[cfg(test)]
mod tests {
    use super::*;
    use crate::clock::MockEnvironment;
    use crate::parser;

    /// Helper: parse + evaluate an expression against a JSON input.
    fn eval_with_input(expr: &str, json: &serde_json::Value) -> serde_json::Value {
        let arena = Bump::new();
        let env = MockEnvironment::new(42);
        let ast = parser::parse(expr).expect("parse failed");
        let input = Value::from_json(&arena, json);
        let evaluator = Evaluator::new(&arena, &env, None, 1000, Some(5000));
        let result = evaluator.evaluate_input(&ast, input).expect("eval failed");
        value_to_json(result)
    }

    /// Helper: parse + evaluate an expression with no input.
    fn eval(expr: &str) -> serde_json::Value {
        eval_with_input(expr, &serde_json::Value::Null)
    }

    /// Convert a Value back to serde_json::Value for easy assertion.
    fn value_to_json(val: &Value<'_>) -> serde_json::Value {
        match val {
            Value::Undefined => serde_json::Value::Null,
            Value::Null => serde_json::Value::Null,
            Value::Bool(b) => serde_json::Value::Bool(*b),
            Value::Number(n) => serde_json::json!(*n),
            #[cfg(feature = "bigdecimal")]
            Value::Decimal(n) => serde_json::from_str(n).unwrap(),
            Value::String(ref s) => serde_json::Value::String(s.as_str().to_string()),
            Value::Array(ref a, _) => {
                let arr: Vec<serde_json::Value> = a.iter().map(|v| value_to_json(v)).collect();
                serde_json::Value::Array(arr)
            }
            Value::Object(ref o) => {
                let mut map = serde_json::Map::new();
                for (k, v) in o.iter() {
                    map.insert(k.to_string(), value_to_json(v));
                }
                serde_json::Value::Object(map)
            }
            Value::Range(ref r) => {
                let arr: Vec<serde_json::Value> = (r.start()..=r.end())
                    .map(|i| serde_json::json!(i as f64))
                    .collect();
                serde_json::Value::Array(arr)
            }
            _ => serde_json::Value::Null,
        }
    }

    // -- Literal evaluation --

    #[test]
    fn literal_number() {
        assert_eq!(eval("42"), serde_json::json!(42.0));
    }

    #[test]
    fn literal_string() {
        assert_eq!(eval(r#""hello""#), serde_json::json!("hello"));
    }

    #[test]
    fn literal_bool_true() {
        assert_eq!(eval("true"), serde_json::json!(true));
    }

    #[test]
    fn literal_bool_false() {
        assert_eq!(eval("false"), serde_json::json!(false));
    }

    #[test]
    fn literal_null() {
        assert_eq!(eval("null"), serde_json::Value::Null);
    }

    // -- Simple path access --

    #[test]
    fn name_lookup_on_object() {
        let input = serde_json::json!({"name": "Alice", "age": 30});
        assert_eq!(eval_with_input("name", &input), serde_json::json!("Alice"));
    }

    #[test]
    fn nested_path_access() {
        let input = serde_json::json!({"address": {"city": "Paris"}});
        assert_eq!(
            eval_with_input("address.city", &input),
            serde_json::json!("Paris")
        );
    }

    #[test]
    fn missing_field_returns_undefined() {
        let input = serde_json::json!({"a": 1});
        // Undefined gets serialized as null
        assert_eq!(eval_with_input("b", &input), serde_json::Value::Null);
    }

    // -- Binary arithmetic --

    #[test]
    fn addition() {
        assert_eq!(eval("2 + 3"), serde_json::json!(5.0));
    }

    #[test]
    fn subtraction() {
        assert_eq!(eval("10 - 4"), serde_json::json!(6.0));
    }

    #[test]
    fn multiplication() {
        assert_eq!(eval("6 * 7"), serde_json::json!(42.0));
    }

    #[test]
    fn division() {
        assert_eq!(eval("15 / 3"), serde_json::json!(5.0));
    }

    #[test]
    fn modulus() {
        assert_eq!(eval("17 % 5"), serde_json::json!(2.0));
    }

    #[test]
    fn arithmetic_with_fields() {
        let input = serde_json::json!({"x": 10, "y": 3});
        assert_eq!(eval_with_input("x + y", &input), serde_json::json!(13.0));
    }

    // -- Comparison operators --

    #[test]
    fn less_than() {
        assert_eq!(eval("1 < 2"), serde_json::json!(true));
        assert_eq!(eval("2 < 1"), serde_json::json!(false));
    }

    #[test]
    fn greater_than() {
        assert_eq!(eval("5 > 3"), serde_json::json!(true));
        assert_eq!(eval("3 > 5"), serde_json::json!(false));
    }

    #[test]
    fn less_than_equal() {
        assert_eq!(eval("1 <= 1"), serde_json::json!(true));
        assert_eq!(eval("2 <= 1"), serde_json::json!(false));
    }

    #[test]
    fn greater_than_equal() {
        assert_eq!(eval("5 >= 5"), serde_json::json!(true));
        assert_eq!(eval("3 >= 5"), serde_json::json!(false));
    }

    #[test]
    fn equal() {
        assert_eq!(eval("1 = 1"), serde_json::json!(true));
        assert_eq!(eval("1 = 2"), serde_json::json!(false));
    }

    #[test]
    fn not_equal() {
        assert_eq!(eval("1 != 2"), serde_json::json!(true));
        assert_eq!(eval("1 != 1"), serde_json::json!(false));
    }

    // -- Boolean operators --

    #[test]
    fn and_operator() {
        assert_eq!(eval("true and true"), serde_json::json!(true));
        assert_eq!(eval("true and false"), serde_json::json!(false));
        assert_eq!(eval("false and true"), serde_json::json!(false));
    }

    #[test]
    fn or_operator() {
        assert_eq!(eval("true or false"), serde_json::json!(true));
        assert_eq!(eval("false or true"), serde_json::json!(true));
        assert_eq!(eval("false or false"), serde_json::json!(false));
    }

    // -- Array construction --

    #[test]
    fn array_constructor() {
        assert_eq!(eval("[1, 2, 3]"), serde_json::json!([1.0, 2.0, 3.0]));
    }

    #[test]
    fn empty_array() {
        assert_eq!(eval("[]"), serde_json::json!([]));
    }

    // -- Ternary --

    #[test]
    fn ternary_true_branch() {
        assert_eq!(eval("true ? 1 : 2"), serde_json::json!(1.0));
    }

    #[test]
    fn ternary_false_branch() {
        assert_eq!(eval("false ? 1 : 2"), serde_json::json!(2.0));
    }

    #[test]
    fn ternary_no_false_branch() {
        // Without false branch, undefined -> null
        assert_eq!(eval("false ? 1"), serde_json::Value::Null);
    }

    // -- Concatenation --

    #[test]
    fn string_concat() {
        assert_eq!(
            eval(r#""hello" & " " & "world""#),
            serde_json::json!("hello world")
        );
    }

    #[test]
    fn concat_mixed_types() {
        assert_eq!(eval(r#""count: " & 42"#), serde_json::json!("count: 42"));
    }

    // -- Variable binding --

    #[test]
    fn variable_binding_and_use() {
        assert_eq!(eval("($x := 10; $x + 5)"), serde_json::json!(15.0));
    }

    // -- Range operator --

    #[test]
    fn range_operator() {
        assert_eq!(eval("[1..3]"), serde_json::json!([1.0, 2.0, 3.0]));
    }

    // -- Unary minus --

    #[test]
    fn unary_minus() {
        assert_eq!(eval("-5"), serde_json::json!(-5.0));
    }

    // -- Lambda and function calls --

    #[test]
    fn lambda_definition_and_call() {
        assert_eq!(
            eval("($f := function($x){ $x * 2 }; $f(5))"),
            serde_json::json!(10.0)
        );
    }

    // -- Context variable ($) --

    #[test]
    fn context_variable() {
        let input = serde_json::json!(42);
        assert_eq!(eval_with_input("$", &input), serde_json::json!(42.0));
    }

    // -- Depth limit --

    #[test]
    fn depth_limit_exceeded() {
        let arena = Bump::new();
        let env = MockEnvironment::new(42);
        // Build a deeply nested expression that forces many evaluate() calls.
        // Each nested parenthesized block adds depth.
        // With max_depth=5, nesting 10 levels should trigger it.
        let mut expr = String::from("1");
        for _ in 0..20 {
            expr = format!("({expr} + 1)");
        }
        let ast = parser::parse(&expr).expect("parse failed");
        let input = Value::null(&arena);
        let evaluator = Evaluator::new(&arena, &env, None, 5, Some(5000));
        let result = evaluator.evaluate_input(&ast, input);
        assert!(result.is_err());
        match result.unwrap_err() {
            Error::DepthLimitExceeded { .. } => {} // expected
            other => panic!("Expected DepthLimitExceeded, got: {other}"),
        }
    }

    // -- Wildcard --

    #[test]
    fn wildcard_on_object() {
        let input = serde_json::json!({"a": 1, "b": 2});
        let result = eval_with_input("*", &input);
        // Wildcard returns all values; order may vary
        if let serde_json::Value::Array(arr) = result {
            assert_eq!(arr.len(), 2);
            assert!(arr.contains(&serde_json::json!(1.0)));
            assert!(arr.contains(&serde_json::json!(2.0)));
        } else {
            panic!("Expected array from wildcard, got: {result:?}");
        }
    }

    #[test]
    fn phone_filter_on_array_input() {
        let input = serde_json::json!([
            {"phone": [{"number": 0}]},
            {"phone": [{"number": 1}]},
            {"phone": [{"number": 2}]}
        ]);
        let result = eval_with_input("phone[0]", &input);
        assert_eq!(result, serde_json::json!({"number": 0.0}));
    }
}
