//! AST post-processing: path optimization, predicate flattening, tail-call optimization.

use crate::{Error, Result, Span};
use std::mem::take;

use super::ast::*;

impl Ast {
    pub fn process(self) -> Result<Ast> {
        let result = process_ast(self)?;
        // A `%` that reached the top found no step to be the parent of.
        if !result.seeking_parent.is_empty() {
            return Err(Error::S0217CannotDeriveParent(result.span));
        }
        Ok(result)
    }
}

// ---------------------------------------------------------------------------
// The parent operator
//
// `%` means the context in which an earlier step of the path was evaluated.
// Which step is worked out here, as in the JSONata reference implementation:
// each `%` becomes a slot that travels up the tree (`push_ancestry`) until a
// path can walk it back over its steps (`resolve_ancestry`, `seek_parent`).
// The step it lands on records the slot's label and, when evaluated, binds
// its context under that label for the `%` to look up.
// ---------------------------------------------------------------------------

/// Hand the unresolved `%` references of `value` to the node that contains it.
fn push_ancestry(result: &mut Ast, value: &Ast) {
    result
        .seeking_parent
        .extend(value.seeking_parent.iter().cloned());
}

/// Move `slot` one node back. A step that selects from its context takes the
/// slot down a level, and records it on reaching level 0; a `%` takes it up
/// one. A block or path is entered from its end. Through anything else the
/// ancestor cannot be traced.
fn seek_parent(node: &mut Ast, mut slot: ParentSlot) -> Result<ParentSlot> {
    match node.kind {
        AstKind::Name(..) | AstKind::Wildcard => {
            slot.level = slot.level.saturating_sub(1);
            if slot.level == 0 {
                node.ancestors.push(slot.label.clone());
                node.tuple = true;
            }
        }
        AstKind::Parent(..) => slot.level += 1,
        AstKind::Block(ref mut exprs) => {
            if let Some(last) = exprs.last_mut() {
                slot = seek_parent(last, slot)?;
                node.tuple = true;
            }
        }
        AstKind::Path(ref mut steps) => {
            let mut index = steps.len();
            while index > 0 {
                index -= 1;
                slot = seek_parent(&mut steps[index], slot)?;
                if slot.level == 0 {
                    break;
                }
            }
            node.tuple = true;
        }
        _ => return Err(Error::S0217CannotDeriveParent(node.span)),
    }
    Ok(slot)
}

/// Walk the `%` references of a path's last step back over the steps before
/// it. Those that pass the first step stay unresolved on the path itself, for
/// an enclosing path to continue with.
fn resolve_ancestry(path: &mut Ast) -> Result<()> {
    let AstKind::Path(ref mut steps) = path.kind else {
        return Ok(());
    };
    let Some(last) = steps.len().checked_sub(1) else {
        return Ok(());
    };
    let mut slots = std::mem::take(&mut steps[last].seeking_parent);
    let mut unresolved = Vec::new();
    for slot in slots.iter_mut() {
        let mut index = last;
        while slot.level > 0 {
            if index == 0 {
                unresolved.push(slot.clone());
                break;
            }
            index -= 1;
            // Steps in a row that bind their focus share one context.
            while index > 0 && steps[index].focus.is_some() && steps[index - 1].focus.is_some() {
                index -= 1;
            }
            *slot = seek_parent(&mut steps[index], slot.clone())?;
        }
    }
    steps[last].seeking_parent = slots;
    path.seeking_parent.extend(unresolved);
    Ok(())
}

pub fn process_ast(node: Ast) -> Result<Ast> {
    let mut node = node;
    let keep_array = node.keep_array;

    let mut result = match node.kind {
        AstKind::Name(..) => process_name(node)?,
        AstKind::Block(..) => process_block(node)?,
        AstKind::Unary(..) => process_unary(node)?,
        AstKind::Binary(..) => process_binary(node)?,
        AstKind::GroupBy(ref mut lhs, ref mut rhs) => process_group_by(node.span, lhs, rhs)?,
        AstKind::OrderBy(ref mut lhs, ref mut rhs) => process_order_by(node.span, lhs, rhs)?,
        AstKind::Function {
            ref mut proc,
            ref mut args,
            ..
        } => {
            process_function(proc, args)?;
            let seeking: Vec<ParentSlot> = args
                .iter()
                .flat_map(|arg| arg.seeking_parent.iter().cloned())
                .collect();
            node.seeking_parent.extend(seeking);
            node
        }
        AstKind::Lambda { ref mut body, .. } => {
            process_lambda(body)?;
            node
        }
        AstKind::Ternary { .. } => process_ternary(node)?,
        AstKind::Transform { .. } => process_transform(node)?,
        AstKind::Parent(..) => {
            // Its place in the source makes the label unique.
            let label = format!("!{}", node.span.start);
            let mut result = Ast::new(AstKind::Parent(label.clone()), node.span);
            result.seeking_parent.push(ParentSlot { label, level: 1 });
            result
        }
        _ => node,
    };

    if keep_array {
        result.keep_array = true;
    }

    Ok(result)
}

fn process_name(node: Ast) -> Result<Ast> {
    let span = node.span;
    let keep_singleton_array = node.keep_array;
    let mut result = Ast::new(AstKind::Path(vec![node]), span);
    result.keep_singleton_array = keep_singleton_array;
    Ok(result)
}

fn process_block(node: Ast) -> Result<Ast> {
    let mut node = node;
    let mut seeking = Vec::new();
    if let AstKind::Block(ref mut exprs) = node.kind {
        for expr in exprs {
            *expr = process_ast(take(expr))?;
            seeking.extend(expr.seeking_parent.iter().cloned());
        }
    }
    node.seeking_parent.extend(seeking);
    Ok(node)
}

fn process_ternary(node: Ast) -> Result<Ast> {
    let mut node = node;
    let mut seeking = Vec::new();
    if let AstKind::Ternary {
        ref mut cond,
        ref mut truthy,
        ref mut falsy,
    } = node.kind
    {
        **cond = process_ast(take(cond))?;
        seeking.extend(cond.seeking_parent.iter().cloned());
        **truthy = process_ast(take(truthy))?;
        seeking.extend(truthy.seeking_parent.iter().cloned());
        if let Some(ref mut falsy) = falsy {
            **falsy = process_ast(take(falsy))?;
            seeking.extend(falsy.seeking_parent.iter().cloned());
        }
    }
    node.seeking_parent.extend(seeking);
    Ok(node)
}

fn process_transform(node: Ast) -> Result<Ast> {
    let mut node = node;
    if let AstKind::Transform {
        ref mut pattern,
        ref mut update,
        ref mut delete,
    } = node.kind
    {
        **pattern = process_ast(take(pattern))?;
        **update = process_ast(take(update))?;
        if let Some(ref mut delete) = delete {
            **delete = process_ast(take(delete))?;
        }
    }
    Ok(node)
}

fn process_unary(node: Ast) -> Result<Ast> {
    let mut node = node;
    match node.kind {
        AstKind::Unary(UnaryOp::Minus(value)) => {
            let mut result = process_ast(*value)?;
            match result.kind {
                AstKind::Number(ref mut v) => {
                    *v = -*v;
                    Ok(result)
                }
                _ => {
                    let seeking = result.seeking_parent.clone();
                    let mut negated =
                        Ast::new(AstKind::Unary(UnaryOp::Minus(Box::new(result))), node.span);
                    negated.seeking_parent = seeking;
                    Ok(negated)
                }
            }
        }
        AstKind::Unary(UnaryOp::ArrayConstructor(ref mut exprs)) => {
            let mut seeking = Vec::new();
            for expr in exprs {
                *expr = process_ast(take(expr))?;
                seeking.extend(expr.seeking_parent.iter().cloned());
            }
            node.seeking_parent.extend(seeking);
            Ok(node)
        }
        AstKind::Unary(UnaryOp::ObjectConstructor(ref mut object)) => {
            let mut seeking = Vec::new();
            for pair in object {
                let key = take(&mut pair.0);
                let value = take(&mut pair.1);
                *pair = (process_ast(key)?, process_ast(value)?);
                seeking.extend(pair.0.seeking_parent.iter().cloned());
                seeking.extend(pair.1.seeking_parent.iter().cloned());
            }
            node.seeking_parent.extend(seeking);
            Ok(node)
        }
        _ => Ok(node),
    }
}

fn process_binary(node: Ast) -> Result<Ast> {
    let mut node = node;
    match node.kind {
        AstKind::Binary(BinaryOp::Map, ref mut lhs, ref mut rhs) => {
            process_path(node.span, lhs, rhs)
        }
        AstKind::Binary(BinaryOp::Predicate, ref mut lhs, ref mut rhs) => {
            process_predicate(node.span, lhs, rhs)
        }
        AstKind::Binary(BinaryOp::FocusBind, ref mut lhs, ref mut rhs) => {
            process_focus_bind(node.span, node.keep_array, lhs, rhs)
        }
        AstKind::Binary(BinaryOp::IndexBind, ref mut lhs, ref mut rhs) => {
            process_index_bind(node.span, lhs, rhs)
        }
        AstKind::Binary(_, ref mut lhs, ref mut rhs) => {
            **lhs = process_ast(take(lhs))?;
            **rhs = process_ast(take(rhs))?;
            let mut seeking = lhs.seeking_parent.clone();
            seeking.extend(rhs.seeking_parent.iter().cloned());
            node.seeking_parent.extend(seeking);
            Ok(node)
        }
        _ => Ok(node),
    }
}

fn process_path(span: Span, lhs: &mut Box<Ast>, rhs: &mut Box<Ast>) -> Result<Ast> {
    let left_step = process_ast(take(lhs))?;
    let mut rest = process_ast(take(rhs))?;

    let mut result = if matches!(left_step.kind, AstKind::Path(_)) {
        left_step
    } else {
        // A path that starts with `%` looks for the parent of whatever the
        // path itself is a step of.
        let seeking = match left_step.kind {
            AstKind::Parent(..) => left_step.seeking_parent.clone(),
            _ => Vec::new(),
        };
        let mut path = Ast::new(AstKind::Path(vec![left_step]), span);
        path.seeking_parent = seeking;
        path
    };

    if let AstKind::Path(ref mut steps) = result.kind {
        if let AstKind::Path(ref mut rest_steps) = rest.kind {
            steps.append(rest_steps);
        } else {
            rest.stages = rest.predicates.take();
            steps.push(rest);
        }

        let mut keep_singleton_array = false;
        let last_index = steps.len() - 1;

        for (step_index, step) in steps.iter_mut().enumerate() {
            match step.kind {
                AstKind::Number(..) | AstKind::Bool(..) | AstKind::Null => {
                    return Err(Error::S0213InvalidStep(step.span, "TODO".to_string()));
                }
                #[cfg(feature = "bigdecimal")]
                AstKind::Decimal(..) => {
                    return Err(Error::S0213InvalidStep(step.span, "number".to_string()));
                }
                AstKind::String(ref s) => {
                    step.kind = AstKind::Name(s.clone());
                }
                AstKind::Unary(UnaryOp::ArrayConstructor(..))
                    if step_index == 0 || step_index == last_index =>
                {
                    step.cons_array = true;
                }
                _ => (),
            }
            keep_singleton_array = keep_singleton_array || step.keep_array;
        }

        result.keep_singleton_array = keep_singleton_array;
    }

    resolve_ancestry(&mut result)?;
    Ok(result)
}

fn process_predicate(span: Span, lhs: &mut Box<Ast>, rhs: &mut Box<Ast>) -> Result<Ast> {
    let mut result = process_ast(take(lhs))?;
    let mut in_path = false;

    let node = if let AstKind::Path(ref mut steps) = result.kind {
        in_path = true;
        let last_index = steps.len() - 1;
        &mut steps[last_index]
    } else {
        &mut result
    };

    if node.group_by.is_some() {
        return Err(Error::S0209InvalidPredicate(span));
    }

    let mut predicate = process_ast(take(rhs))?;
    // Inside a predicate the context is an item the step selected, so the
    // parent is the context of the step itself.
    for slot in predicate.seeking_parent.iter_mut() {
        if slot.level == 1 {
            *slot = seek_parent(node, slot.clone())?;
        } else {
            slot.level -= 1;
        }
    }
    push_ancestry(node, &predicate);
    let filter = Ast::new(AstKind::Filter(Box::new(predicate)), span);

    if in_path {
        match node.stages {
            None => node.stages = Some(vec![filter]),
            Some(ref mut stages) => stages.push(filter),
        }
    } else {
        match node.predicates {
            None => node.predicates = Some(vec![filter]),
            Some(ref mut predicates) => predicates.push(filter),
        }
    }

    Ok(result)
}

fn process_focus_bind(
    span: Span,
    keep_array: bool,
    lhs: &mut Box<Ast>,
    rhs: &mut Box<Ast>,
) -> Result<Ast> {
    let mut result = process_ast(take(lhs))?;
    let step = if let AstKind::Path(ref mut steps) = result.kind {
        let last_index = steps.len() - 1;
        &mut steps[last_index]
    } else {
        &mut result
    };

    if step.stages.is_some() || step.predicates.is_some() {
        return Err(Error::S0215BindingAfterPredicates(span));
    }

    if let AstKind::Sort(..) = step.kind {
        return Err(Error::S0216BindingAfterSort(span));
    }

    if keep_array {
        step.keep_array = true;
    }

    let focus = if let AstKind::Var(ref var) = rhs.kind {
        var.clone()
    } else {
        unreachable!()
    };
    step.focus = Some(focus);
    step.tuple = true;

    Ok(result)
}

fn process_index_bind(span: Span, lhs: &mut Box<Ast>, rhs: &mut Box<Ast>) -> Result<Ast> {
    let mut result = process_ast(take(lhs))?;
    let mut is_path = false;

    let step = if let AstKind::Path(ref mut steps) = result.kind {
        is_path = true;
        let last_index = steps.len() - 1;
        &mut steps[last_index]
    } else {
        if result.predicates.is_some() {
            result.stages = result.predicates.take();
        }
        &mut result
    };

    step.tuple = true;

    let index = if let AstKind::Var(ref var) = rhs.kind {
        var.clone()
    } else {
        unreachable!()
    };

    match step.stages {
        None => step.index = Some(index),
        Some(ref mut stages) => {
            let index = Ast::new(AstKind::Index(index), span);
            stages.push(index);
        }
    }

    Ok(if !is_path {
        Ast::new(AstKind::Path(vec![result]), span)
    } else {
        result
    })
}

fn process_group_by(span: Span, lhs: &mut Box<Ast>, rhs: &mut Object) -> Result<Ast> {
    let mut result = process_ast(take(lhs))?;

    if result.group_by.is_some() {
        return Err(Error::S0210MultipleGroupBy(span));
    }

    for pair in rhs.iter_mut() {
        let key = take(&mut pair.0);
        let value = take(&mut pair.1);
        *pair = (process_ast(key)?, process_ast(value)?);
    }

    result.group_by = Some((span, take(rhs)));
    Ok(result)
}

fn process_order_by(span: Span, lhs: &mut Box<Ast>, rhs: &mut SortTerms) -> Result<Ast> {
    let lhs = process_ast(take(lhs))?;

    let mut result = if matches!(lhs.kind, AstKind::Path(_)) {
        lhs
    } else {
        Ast::new(AstKind::Path(vec![lhs]), span)
    };

    let mut seeking = Vec::new();
    for pair in rhs.iter_mut() {
        *pair = (process_ast(take(&mut pair.0))?, pair.1);
        seeking.extend(pair.0.seeking_parent.iter().cloned());
    }

    if let AstKind::Path(ref mut steps) = result.kind {
        let mut sort = Ast::new(AstKind::Sort(take(rhs)), span);
        sort.seeking_parent = seeking;
        steps.push(sort);
    }

    resolve_ancestry(&mut result)?;
    Ok(result)
}

fn process_function(proc: &mut Box<Ast>, args: &mut [Ast]) -> Result<()> {
    **proc = process_ast(take(&mut **proc))?;
    for arg in args.iter_mut() {
        *arg = process_ast(take(arg))?;
    }
    Ok(())
}

fn process_lambda(body: &mut Box<Ast>) -> Result<()> {
    let new_body = process_ast(take(body))?;
    let new_body = tail_call_optimize(new_body)?;
    **body = new_body;
    Ok(())
}

fn tail_call_optimize(mut expr: Ast) -> Result<Ast> {
    match &mut expr.kind {
        // A partial application (`$f(?)`) makes a function, it does not call
        // one, so there is no call to defer.
        AstKind::Function {
            is_partial: false, ..
        } if expr.predicates.is_none() => {
            let span = expr.span;
            let thunk = Ast::new(
                AstKind::Lambda {
                    name: String::from("thunk"),
                    args: vec![],
                    thunk: true,
                    body: Box::new(expr),
                    signature: None,
                },
                span,
            );
            Ok(thunk)
        }
        AstKind::Ternary { truthy, falsy, .. } => {
            **truthy = tail_call_optimize(take(truthy))?;
            if let Some(inner) = falsy {
                *falsy = Some(Box::new(tail_call_optimize(take(inner))?));
            }
            Ok(expr)
        }
        AstKind::Block(statements) => {
            let length = statements.len();
            if length > 0 {
                statements[length - 1] = tail_call_optimize(take(&mut statements[length - 1]))?;
            }
            Ok(expr)
        }
        _ => Ok(expr),
    }
}
