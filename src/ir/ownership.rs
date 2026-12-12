//! Frees objects the compiler proves nothing else holds (#123).
//!
//! Oite has no garbage collector. A value is freed at a point the compiler
//! chose, where it proved the value has no other holder. This pass is the
//! first, narrowest case of that proof: an object literal that never
//! leaves the block that made it.
//!
//! An object `v = new.object` in block `B` is freed at the end of `B` when:
//!
//! - every use of `v`, or of a value that holds it, is in `B`, and is one
//!   of: a read or write of one of the properties the literal itself
//!   stores (so no getter or setter can run and see the object), a store
//!   into a local, a load from that local, or a copy;
//! - every local the object is stored into is used only in `B`, and its
//!   first use in `B` is a store, so no load in `B` can see the object of
//!   an earlier run of `B`. A global counts as a local when no other block
//!   of any function names it: only the program's own code reads a global
//!   (there is no `eval` or `globalThis`). The runtime looks up a few
//!   built-in classes by name (`Error`, `Array`), so a global whose name
//!   starts with a capital letter is never one;
//! - `B` does not suspend (`await`): the frame of a suspended function
//!   lives on, so `B` is not over when it suspends.
//!
//! Anything else (passing the object to a call, storing it in a global, a
//! property or an array, returning it, capturing it) leaves it alone: it
//! then lives until the program exits, as before. Freeing frees the object
//! only; its property values may have other holders.

use super::alloc_hints::literal_props;
use super::{BasicBlock, IrFunction, IrModule, IrOp, ValueId};
use std::collections::{HashMap, HashSet};

/// A variable that can hold the object: a local slot or a global.
#[derive(Clone, PartialEq, Eq, Hash)]
enum Place {
    Local(u32),
    Global(String),
}

/// The place `op` stores to, and what it stores.
fn store(op: &IrOp) -> Option<(Place, ValueId)> {
    match op {
        IrOp::StoreLocal(slot, v) => Some((Place::Local(*slot), *v)),
        IrOp::StoreGlobal(name, v) => Some((Place::Global(name.clone()), *v)),
        _ => None,
    }
}

/// The place `op` reads, and the value it reads into.
fn load(op: &IrOp) -> Option<(Place, ValueId)> {
    match op {
        IrOp::LoadLocal(d, slot) => Some((Place::Local(*slot), *d)),
        IrOp::LoadGlobal(d, name) | IrOp::TypeOfGlobal(d, name) => {
            Some((Place::Global(name.clone()), *d))
        }
        _ => None,
    }
}

/// For each global, the (function, block) pairs that name it.
type GlobalSites = HashMap<String, HashSet<(usize, usize)>>;

/// Run `free_dead_objects` on every function of `module`.
pub fn free_dead_objects_module(module: &mut IrModule) {
    let mut globals: GlobalSites = HashMap::new();
    for (f, func) in module.functions.iter().enumerate() {
        for (b, block) in func.blocks.iter().enumerate() {
            for op in &block.ops {
                if let Some((Place::Global(name), _)) = store(op).or_else(|| load(op)) {
                    globals.entry(name).or_default().insert((f, b));
                }
            }
        }
    }
    for (f, func) in module.functions.iter_mut().enumerate() {
        free_objects(func, f, &globals);
    }
}

/// Insert a `FreeObject` at the end of the block of each object literal
/// in `func` that never leaves its block (see the module docs). Globals
/// do not count as locals here: other functions may name them.
pub fn free_dead_objects(func: &mut IrFunction) {
    free_objects(func, 0, &HashMap::new());
}

/// `free_dead_objects` for function number `f` of a module whose globals
/// are named at `globals`.
fn free_objects(func: &mut IrFunction, f: usize, globals: &GlobalSites) {
    let literals = literal_props(func, crate::runtime::heap::MAX_INLINE_SLOTS);
    if literals.is_empty() {
        return;
    }

    // The blocks that use each value, and each local.
    let mut value_blocks: HashMap<ValueId, HashSet<usize>> = HashMap::new();
    let mut local_blocks: HashMap<u32, HashSet<usize>> = HashMap::new();
    for (b, block) in func.blocks.iter().enumerate() {
        for op in &block.ops {
            for v in op.uses() {
                value_blocks.entry(v).or_default().insert(b);
            }
            if let IrOp::LoadLocal(_, slot) | IrOp::StoreLocal(slot, _) = op {
                local_blocks.entry(*slot).or_default().insert(b);
            }
        }
        for v in block.terminator.uses() {
            value_blocks.entry(v).or_default().insert(b);
        }
    }

    let mut frees: Vec<(usize, ValueId)> = Vec::new();
    for (b, block) in func.blocks.iter().enumerate() {
        for (i, op) in block.ops.iter().enumerate() {
            let IrOp::NewObject(obj) = op else { continue };
            let Some(names) = literals.get(obj) else {
                continue;
            };
            let only_here = |place: &Place| match place {
                Place::Local(slot) => local_blocks
                    .get(slot)
                    .is_some_and(|blocks| blocks.len() == 1 && blocks.contains(&b)),
                Place::Global(name) => {
                    !name.starts_with(|c: char| c.is_ascii_uppercase())
                        && globals
                            .get(name)
                            .is_some_and(|sites| sites.len() == 1 && sites.contains(&(f, b)))
                }
            };
            if stays_in_block(block, i, *obj, names, b, &value_blocks, &only_here) {
                frees.push((b, *obj));
            }
        }
    }
    for (b, obj) in frees {
        func.blocks[b].ops.push(IrOp::FreeObject(obj));
    }
}

/// Whether the object `obj`, made by `block.ops[at]`, is held by nothing
/// once `block` ends.
fn stays_in_block(
    block: &BasicBlock,
    at: usize,
    obj: ValueId,
    names: &[String],
    b: usize,
    value_blocks: &HashMap<ValueId, HashSet<usize>>,
    only_here: &dyn Fn(&Place) -> bool,
) -> bool {
    // Values that hold the object, and places that hold it now.
    let mut held: HashSet<ValueId> = HashSet::from([obj]);
    let mut in_places: HashSet<Place> = HashSet::new();
    // Every place that has held it.
    let mut places: HashSet<Place> = HashSet::new();
    let own = |name: &String| names.contains(name);

    for op in &block.ops[at + 1..] {
        match op {
            IrOp::SetProp(target, name, value) => {
                if held.contains(value) || (held.contains(target) && !own(name)) {
                    return false;
                }
            }
            IrOp::GetProp(_, target, name) => {
                if held.contains(target) && !own(name) {
                    return false;
                }
            }
            IrOp::StoreLocal(..) | IrOp::StoreGlobal(..) => {
                let (place, value) = store(op).unwrap();
                if held.contains(&value) {
                    in_places.insert(place.clone());
                    places.insert(place);
                } else {
                    in_places.remove(&place);
                }
            }
            IrOp::LoadLocal(..) | IrOp::LoadGlobal(..) | IrOp::TypeOfGlobal(..) => {
                let (place, dst) = load(op).unwrap();
                if in_places.contains(&place) {
                    held.insert(dst);
                }
            }
            IrOp::Copy(dst, src) | IrOp::Move(dst, src) => {
                if held.contains(src) {
                    held.insert(*dst);
                }
            }
            IrOp::Await(_, _) | IrOp::ResumePoint(_) => return false,
            IrOp::Loc(_) => {}
            other => {
                if other.uses().iter().any(|v| held.contains(v)) {
                    return false;
                }
            }
        }
    }
    if block.terminator.uses().iter().any(|v| held.contains(v)) {
        return false;
    }
    // No other block sees a value that holds it.
    if held.iter().any(|v| {
        value_blocks
            .get(v)
            .is_some_and(|blocks| blocks.iter().any(|&other| other != b))
    }) {
        return false;
    }
    // Its places are this block's alone, and each is stored before it is
    // read: a load cannot see the object of an earlier run of the block.
    places.iter().all(|place| {
        let first = block.ops.iter().find_map(|op| {
            if store(op).is_some_and(|(p, _)| p == *place) {
                Some(true)
            } else if load(op).is_some_and(|(p, _)| p == *place) {
                Some(false)
            } else {
                None
            }
        });
        only_here(place) && first == Some(true)
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::ir::{BasicBlock, BlockId, IrType, Literal, Terminator};

    fn func(ops: Vec<IrOp>, terminator: Terminator) -> IrFunction {
        let mut f = IrFunction::new("f".to_string());
        f.locals.push(("o".to_string(), IrType::Any));
        let mut block = BasicBlock::new(BlockId(0));
        block.ops = ops;
        block.terminator = terminator;
        f.blocks.push(block);
        f
    }

    fn v(n: u32) -> ValueId {
        ValueId(n)
    }

    fn literal(obj: u32) -> Vec<IrOp> {
        vec![
            IrOp::Const(v(1), Literal::Number(1.0)),
            IrOp::NewObject(v(obj)),
            IrOp::SetProp(v(obj), "a".to_string(), v(1)),
        ]
    }

    fn freed(f: &IrFunction) -> bool {
        f.blocks[0]
            .ops
            .iter()
            .any(|op| matches!(op, IrOp::FreeObject(_)))
    }

    #[test]
    fn frees_a_literal_read_through_a_local() {
        let mut ops = literal(5);
        ops.extend([
            IrOp::StoreLocal(0, v(5)),
            IrOp::LoadLocal(v(6), 0),
            IrOp::GetProp(v(7), v(6), "a".to_string()),
        ]);
        let mut f = func(ops, Terminator::Return(Some(v(7))));
        free_dead_objects(&mut f);
        assert!(freed(&f));
        assert!(matches!(f.blocks[0].ops.last(), Some(IrOp::FreeObject(o)) if *o == v(5)));
    }

    #[test]
    fn keeps_a_returned_literal() {
        let mut f = func(literal(5), Terminator::Return(Some(v(5))));
        free_dead_objects(&mut f);
        assert!(!freed(&f));
    }

    #[test]
    fn keeps_a_literal_passed_to_a_call() {
        let mut ops = literal(5);
        ops.push(IrOp::Call(v(8), v(1), vec![v(5)]));
        let mut f = func(ops, Terminator::Return(None));
        free_dead_objects(&mut f);
        assert!(!freed(&f));
    }

    #[test]
    fn keeps_a_literal_stored_in_a_global() {
        let mut ops = literal(5);
        ops.push(IrOp::StoreGlobal("g".to_string(), v(5)));
        let mut f = func(ops, Terminator::Return(None));
        free_dead_objects(&mut f);
        assert!(!freed(&f));
    }

    #[test]
    fn keeps_a_literal_stored_in_another_object() {
        let mut ops = literal(5);
        ops.extend([
            IrOp::NewObject(v(9)),
            IrOp::SetProp(v(9), "inner".to_string(), v(5)),
            IrOp::StoreGlobal("g".to_string(), v(9)),
        ]);
        let mut f = func(ops, Terminator::Return(None));
        free_dead_objects(&mut f);
        assert!(
            !f.blocks[0]
                .ops
                .iter()
                .any(|op| matches!(op, IrOp::FreeObject(o) if *o == v(5)))
        );
    }

    #[test]
    fn keeps_a_literal_read_through_a_property_it_does_not_store() {
        // A getter on the prototype could see the object.
        let mut ops = literal(5);
        ops.push(IrOp::GetProp(v(7), v(5), "b".to_string()));
        let mut f = func(ops, Terminator::Return(Some(v(7))));
        free_dead_objects(&mut f);
        assert!(!freed(&f));
    }

    #[test]
    fn keeps_a_literal_whose_local_is_read_before_it_is_stored() {
        // The load sees the object of the block's previous run.
        let mut ops = vec![IrOp::LoadLocal(v(3), 0)];
        ops.extend(literal(5));
        ops.push(IrOp::StoreLocal(0, v(5)));
        let mut f = func(ops, Terminator::Return(Some(v(3))));
        free_dead_objects(&mut f);
        assert!(!freed(&f));
    }
}
