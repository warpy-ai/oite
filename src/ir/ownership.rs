//! Frees objects the compiler proves nothing else holds (#123).
//!
//! Oite has no garbage collector. A value is freed at a point the compiler
//! chose, where it proved the value has no other holder. This pass covers
//! the first cases of that proof: an object literal or an array that never
//! leaves the block that made it, except to be read by a function it is
//! lent to.
//!
//! An object or array `v` made in block `B` is freed at the end of `B`
//! when:
//!
//! - every use of `v`, or of a value that holds it, is in `B`, and is one
//!   of: a store into a variable, a load from it, a copy, or an access in
//!   place (below);
//! - every variable it is stored into is used only in `B`, and its first
//!   use in `B` is a store, so no load in `B` can see the object of an
//!   earlier run of `B`. A global counts when no other block of any
//!   function names it: only the program's own code reads a global (there
//!   is no `eval` or `globalThis`). The runtime looks up a few built-in
//!   classes by name (`Error`, `Array`), so a global whose name starts with
//!   a capital letter never counts;
//! - `B` does not suspend (`await`): the frame of a suspended function
//!   lives on, so `B` is not over when it suspends.
//!
//! An access in place reads or writes the value without keeping it, and
//! without running code that could keep it:
//!
//! - for an object literal, a read or write of a property the literal
//!   itself sets: an own data property, so no getter or setter runs;
//! - for an array, an element read or write with a number index (an index
//!   never reaches the prototype), `length`, and the built-in methods in
//!   `ARRAY_IN_PLACE` (an array's built-in methods come before anything a
//!   program adds to `Array.prototype`, so these run the runtime's code);
//! - a call to a known function that only accesses that argument in place
//!   (it borrows it): see `Borrows`.
//!
//! Anything else (storing the value in another object, an array, a
//! closure or a variable another block names, returning it, throwing it,
//! passing it to a function that may keep it) leaves it alone: it then
//! lives until the program exits, as before. Freeing frees the object or
//! array only; the values in it may have other holders.

use super::alloc_hints::literal_props;
use super::{BasicBlock, IrFunction, IrModule, IrOp, IrType, Literal, ValueId};
use std::collections::{HashMap, HashSet};

/// A variable that can hold a value: a local slot or a global.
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

/// Built-in array methods that neither keep the array nor return it.
const ARRAY_IN_PLACE: &[&str] = &[
    "push",
    "pop",
    "at",
    "indexOf",
    "lastIndexOf",
    "includes",
    "join",
];

/// One access in place to a tracked value.
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
enum Access {
    /// The property `name`.
    Name(String),
    /// An element at a number index, or `push`.
    Index,
}

/// What a value is, for which accesses leave it in place.
enum Kind<'a> {
    /// An object literal that sets these properties.
    Object(&'a [String]),
    Array,
}

impl Kind<'_> {
    fn allows(&self, access: &Access) -> bool {
        match (self, access) {
            (Kind::Object(names), Access::Name(name)) => names.contains(name),
            (Kind::Object(_), Access::Index) => false,
            (Kind::Array, Access::Name(name)) => name == "length",
            (Kind::Array, Access::Index) => true,
        }
    }
}

/// For each function (by name) and each parameter, the accesses in place
/// the function makes to it, when it does nothing else with it: it borrows
/// the argument and keeps nothing of it once it returns. `None`: it may
/// keep it.
type Borrows = HashMap<String, Vec<Option<HashSet<Access>>>>;

/// For each global, the (function, block) pairs that name it.
type GlobalSites = HashMap<String, HashSet<(usize, usize)>>;

/// What a function's analysis needs to know about the function itself.
struct Facts {
    /// Values that are number constants or typed `number`.
    numbers: HashSet<ValueId>,
    /// Values that are a known function: its name.
    functions: HashMap<ValueId, String>,
}

impl Facts {
    fn of(func: &IrFunction) -> Self {
        let mut numbers: HashSet<ValueId> = func
            .value_types
            .iter()
            .filter(|(_, ty)| **ty == IrType::Number)
            .map(|(v, _)| *v)
            .collect();
        let mut functions = HashMap::new();
        for block in &func.blocks {
            for op in &block.ops {
                match op {
                    IrOp::Const(v, Literal::Number(_)) => {
                        numbers.insert(*v);
                    }
                    IrOp::Const(v, Literal::Function(addr)) => {
                        functions.insert(*v, format!("func_{addr}"));
                    }
                    _ => {}
                }
            }
        }
        Facts { numbers, functions }
    }
}

/// The accesses in place `op` makes to the values in `held`, or `None`
/// when it may keep one of them (or runs code that could). Stores, loads
/// and copies are the caller's to follow; this sees only other ops.
fn accesses(
    op: &IrOp,
    held: &HashSet<ValueId>,
    facts: &Facts,
    borrows: &Borrows,
) -> Option<Vec<Access>> {
    let h = |v: &ValueId| held.contains(v);
    let index = |k: &ValueId| facts.numbers.contains(k) && !h(k);
    let out = match op {
        IrOp::SetProp(target, name, value) => {
            if h(value) {
                return None;
            }
            if h(target) {
                vec![Access::Name(name.clone())]
            } else {
                vec![]
            }
        }
        IrOp::GetProp(_, target, name) if h(target) => vec![Access::Name(name.clone())],
        IrOp::ArrayLen(_, target) if h(target) => vec![Access::Name("length".to_string())],
        IrOp::GetElement(_, target, key) if h(target) => {
            if !index(key) {
                return None;
            }
            vec![Access::Index]
        }
        IrOp::SetElement(target, key, value) => {
            if h(value) || h(key) {
                return None;
            }
            if !h(target) {
                vec![]
            } else if index(key) {
                vec![Access::Index]
            } else {
                return None;
            }
        }
        IrOp::ArrayPush(target, value) => {
            if h(value) {
                return None;
            }
            if h(target) {
                vec![Access::Index]
            } else {
                vec![]
            }
        }
        IrOp::CallMethod(_, recv, name, args)
            if h(recv) && ARRAY_IN_PLACE.contains(&name.as_str()) =>
        {
            if args.iter().any(h) {
                return None;
            }
            vec![Access::Index]
        }
        IrOp::Call(_, callee, args) if args.iter().any(h) => {
            let summary = facts.functions.get(callee).and_then(|f| borrows.get(f))?;
            let mut out = Vec::new();
            for (i, arg) in args.iter().enumerate() {
                if h(arg) {
                    out.extend(summary.get(i)?.as_ref()?.iter().cloned());
                }
            }
            out
        }
        IrOp::Await(_, _) | IrOp::ResumePoint(_) => return None,
        other => {
            if other.uses().iter().any(h) {
                return None;
            }
            vec![]
        }
    };
    Some(out)
}

/// The accesses in place `func` makes to its parameter `param`, or `None`
/// when it may keep it.
fn borrow_of(func: &IrFunction, param: usize, facts: &Facts) -> Option<HashSet<Access>> {
    if func.is_async {
        return None;
    }
    let mut held: HashSet<ValueId> = HashSet::from([ValueId(param as u32)]);
    let mut slots: HashSet<u32> = HashSet::new();
    // Every value that may hold it, whatever the path (a fixpoint).
    loop {
        let before = (held.len(), slots.len());
        for op in func.blocks.iter().flat_map(|b| &b.ops) {
            match op {
                IrOp::StoreLocal(slot, v) if held.contains(v) => {
                    slots.insert(*slot);
                }
                IrOp::LoadLocal(d, slot) if slots.contains(slot) => {
                    held.insert(*d);
                }
                IrOp::Copy(d, s) | IrOp::Move(d, s) if held.contains(s) => {
                    held.insert(*d);
                }
                IrOp::Phi(d, entries) if entries.iter().any(|(_, v)| held.contains(v)) => {
                    held.insert(*d);
                }
                _ => {}
            }
        }
        if (held.len(), slots.len()) == before {
            break;
        }
    }
    let no_borrows = Borrows::new();
    let mut out = HashSet::new();
    for block in &func.blocks {
        for op in &block.ops {
            match op {
                IrOp::StoreLocal(..)
                | IrOp::LoadLocal(..)
                | IrOp::Copy(..)
                | IrOp::Move(..)
                | IrOp::Phi(..)
                | IrOp::Loc(_) => {}
                // `...rest` from this parameter on keeps it in an array.
                IrOp::RestArgs(_, from) if *from as usize <= param => return None,
                // Calls in the callee are not followed: no recursion.
                other => out.extend(accesses(other, &held, facts, &no_borrows)?),
            }
        }
        if block.terminator.uses().iter().any(|v| held.contains(v)) {
            return None;
        }
    }
    Some(out)
}

/// The borrow summary of every function of `module`.
fn borrows_of(module: &IrModule) -> Borrows {
    module
        .functions
        .iter()
        .map(|func| {
            let facts = Facts::of(func);
            let params = (0..func.params.len())
                .map(|i| borrow_of(func, i, &facts))
                .collect();
            (func.name.clone(), params)
        })
        .collect()
}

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
    let borrows = borrows_of(module);
    for (f, func) in module.functions.iter_mut().enumerate() {
        free_objects(func, f, &globals, &borrows);
    }
}

/// Insert a `FreeObject` at the end of the block of each object literal
/// or array in `func` that never leaves its block (see the module docs).
/// Globals and calls do not count here: other functions may see them.
pub fn free_dead_objects(func: &mut IrFunction) {
    free_objects(func, 0, &HashMap::new(), &HashMap::new());
}

/// `free_dead_objects` for function number `f` of a module whose globals
/// are named at `globals` and whose functions borrow as `borrows` says.
fn free_objects(func: &mut IrFunction, f: usize, globals: &GlobalSites, borrows: &Borrows) {
    let literals = literal_props(func, crate::runtime::heap::MAX_INLINE_SLOTS);
    let facts = Facts::of(func);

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
            let (value, kind) = match op {
                IrOp::NewObject(v) => match literals.get(v) {
                    Some(names) => (*v, Kind::Object(names)),
                    None => continue,
                },
                IrOp::NewArray(v) => (*v, Kind::Array),
                _ => continue,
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
            let block_ctx = BlockCtx {
                block,
                b,
                value_blocks: &value_blocks,
                only_here: &only_here,
                facts: &facts,
                borrows,
            };
            if block_ctx.stays(i, value, &kind) {
                frees.push((b, value));
            }
        }
    }
    for (b, value) in frees {
        func.blocks[b].ops.push(IrOp::FreeObject(value));
    }
}

/// One block of a function, and what is known about the function.
struct BlockCtx<'a> {
    block: &'a BasicBlock,
    b: usize,
    value_blocks: &'a HashMap<ValueId, HashSet<usize>>,
    only_here: &'a dyn Fn(&Place) -> bool,
    facts: &'a Facts,
    borrows: &'a Borrows,
}

impl BlockCtx<'_> {
    /// Whether the value `obj` of kind `kind`, made by `block.ops[at]`, is
    /// held by nothing once the block ends.
    fn stays(&self, at: usize, obj: ValueId, kind: &Kind) -> bool {
        let block = self.block;
        // Values that hold it, and places that hold it now.
        let mut held: HashSet<ValueId> = HashSet::from([obj]);
        let mut in_places: HashSet<Place> = HashSet::new();
        // Every place that has held it.
        let mut places: HashSet<Place> = HashSet::new();

        for op in &block.ops[at + 1..] {
            match op {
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
                IrOp::Loc(_) => {}
                other => match accesses(other, &held, self.facts, self.borrows) {
                    Some(list) if list.iter().all(|a| kind.allows(a)) => {}
                    _ => return false,
                },
            }
        }
        if block.terminator.uses().iter().any(|v| held.contains(v)) {
            return false;
        }
        // No other block sees a value that holds it.
        if held.iter().any(|v| {
            self.value_blocks
                .get(v)
                .is_some_and(|blocks| blocks.iter().any(|&other| other != self.b))
        }) {
            return false;
        }
        // Its places are this block's alone, and each is stored before it
        // is read: a load cannot see the value of an earlier run of the block.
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
            (self.only_here)(place) && first == Some(true)
        })
    }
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
    fn frees_an_array_read_by_index() {
        let ops = vec![
            IrOp::Const(v(1), Literal::Number(0.0)),
            IrOp::NewArray(v(5)),
            IrOp::ArrayPush(v(5), v(1)),
            IrOp::GetElement(v(7), v(5), v(1)),
        ];
        let mut f = func(ops, Terminator::Return(Some(v(7))));
        free_dead_objects(&mut f);
        assert!(freed(&f));
    }

    #[test]
    fn frees_an_array_filled_by_its_push_method() {
        let ops = vec![
            IrOp::Const(v(1), Literal::Number(0.0)),
            IrOp::NewArray(v(5)),
            IrOp::CallMethod(v(6), v(5), "push".to_string(), vec![v(1)]),
            IrOp::CallMethod(v(7), v(5), "join".to_string(), vec![]),
        ];
        let mut f = func(ops, Terminator::Return(Some(v(7))));
        free_dead_objects(&mut f);
        assert!(freed(&f));
    }

    #[test]
    fn keeps_an_array_whose_method_returns_it() {
        let ops = vec![
            IrOp::NewArray(v(5)),
            IrOp::CallMethod(v(6), v(5), "reverse".to_string(), vec![]),
        ];
        let mut f = func(ops, Terminator::Return(Some(v(6))));
        free_dead_objects(&mut f);
        assert!(!freed(&f));
    }

    #[test]
    fn keeps_an_object_whose_method_is_called() {
        let mut ops = literal(5);
        ops.push(IrOp::CallMethod(v(6), v(5), "push".to_string(), vec![]));
        let mut f = func(ops, Terminator::Return(None));
        free_dead_objects(&mut f);
        assert!(!freed(&f));
    }

    #[test]
    fn keeps_an_array_read_by_a_key_that_may_not_be_a_number() {
        let ops = vec![
            IrOp::LoadGlobal(v(1), "k".to_string()),
            IrOp::NewArray(v(5)),
            IrOp::GetElement(v(7), v(5), v(1)),
        ];
        let mut f = func(ops, Terminator::Return(Some(v(7))));
        free_dead_objects(&mut f);
        assert!(!freed(&f));
    }

    /// A module of `main` (one block of `ops`) and `func_9`, whose body
    /// is `callee` and which takes one parameter.
    fn module(ops: Vec<IrOp>, callee: Vec<IrOp>, callee_end: Terminator) -> IrModule {
        let mut m = IrModule::new();
        m.functions.push(func(ops, Terminator::Return(None)));
        let mut g = func(callee, callee_end);
        g.name = "func_9".to_string();
        g.params.push(("p".to_string(), IrType::Any));
        m.functions.push(g);
        m
    }

    fn call_with_literal() -> Vec<IrOp> {
        let mut ops = literal(5);
        ops.extend([
            IrOp::Const(v(8), Literal::Function(9)),
            IrOp::Call(v(10), v(8), vec![v(5)]),
        ]);
        ops
    }

    fn module_freed(m: &IrModule) -> bool {
        m.functions[0].blocks[0]
            .ops
            .iter()
            .any(|op| matches!(op, IrOp::FreeObject(o) if *o == v(5)))
    }

    #[test]
    fn frees_a_literal_lent_to_a_function_that_reads_its_fields() {
        let callee = vec![
            IrOp::StoreLocal(0, v(0)),
            IrOp::LoadLocal(v(1), 0),
            IrOp::GetProp(v(2), v(1), "a".to_string()),
        ];
        let mut m = module(call_with_literal(), callee, Terminator::Return(Some(v(2))));
        free_dead_objects_module(&mut m);
        assert!(module_freed(&m));
    }

    #[test]
    fn keeps_a_literal_lent_to_a_function_that_reads_another_field() {
        let callee = vec![IrOp::GetProp(v(2), v(0), "b".to_string())];
        let mut m = module(call_with_literal(), callee, Terminator::Return(Some(v(2))));
        free_dead_objects_module(&mut m);
        assert!(!module_freed(&m));
    }

    #[test]
    fn keeps_a_literal_given_to_a_function_that_returns_it() {
        let callee = vec![IrOp::StoreLocal(0, v(0)), IrOp::LoadLocal(v(1), 0)];
        let mut m = module(call_with_literal(), callee, Terminator::Return(Some(v(1))));
        free_dead_objects_module(&mut m);
        assert!(!module_freed(&m));
    }

    #[test]
    fn keeps_a_literal_given_to_a_function_that_stores_it() {
        let callee = vec![IrOp::StoreGlobal("g".to_string(), v(0))];
        let mut m = module(call_with_literal(), callee, Terminator::Return(None));
        free_dead_objects_module(&mut m);
        assert!(!module_freed(&m));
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
