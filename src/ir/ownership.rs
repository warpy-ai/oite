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
//! An instance `new C(...)` counts as an object literal that sets the
//! properties C's constructor always sets, when C is a plain class the
//! program can only construct (see `classes_of`).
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
    /// Values loaded from a global: its name.
    loaded: HashMap<ValueId, String>,
}

/// Globals that hold one known function for the whole program: stored
/// once, with a function constant. Their name, and the function's.
type GlobalFunctions = HashMap<String, String>;

fn global_functions(module: &IrModule) -> GlobalFunctions {
    let mut stores: HashMap<&str, Vec<Option<String>>> = HashMap::new();
    for func in &module.functions {
        let consts: HashMap<ValueId, usize> = func
            .blocks
            .iter()
            .flat_map(|b| &b.ops)
            .filter_map(|op| match op {
                IrOp::Const(v, Literal::Function(addr)) => Some((*v, *addr)),
                _ => None,
            })
            .collect();
        for op in func.blocks.iter().flat_map(|b| &b.ops) {
            if let IrOp::StoreGlobal(name, v) = op {
                stores
                    .entry(name.as_str())
                    .or_default()
                    .push(consts.get(v).map(|addr| format!("func_{addr}")));
            }
        }
    }
    stores
        .into_iter()
        .filter_map(|(name, values)| match values.as_slice() {
            [Some(f)] => Some((name.to_string(), f.clone())),
            _ => None,
        })
        .collect()
}

impl Facts {
    fn of(func: &IrFunction, global_fns: &GlobalFunctions) -> Self {
        let mut numbers: HashSet<ValueId> = func
            .value_types
            .iter()
            .filter(|(_, ty)| **ty == IrType::Number)
            .map(|(v, _)| *v)
            .collect();
        let mut functions = HashMap::new();
        let mut loaded = HashMap::new();
        for block in &func.blocks {
            for op in &block.ops {
                match op {
                    IrOp::LoadGlobal(v, name) => {
                        loaded.insert(*v, name.clone());
                        if let Some(f) = global_fns.get(name) {
                            functions.insert(*v, f.clone());
                        }
                    }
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
        Facts {
            numbers,
            functions,
            loaded,
        }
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
fn borrows_of(module: &IrModule, global_fns: &GlobalFunctions) -> Borrows {
    module
        .functions
        .iter()
        .map(|func| {
            let facts = Facts::of(func, global_fns);
            let params = (0..func.params.len())
                .map(|i| borrow_of(func, i, &facts))
                .collect();
            (func.name.clone(), params)
        })
        .collect()
}

/// The classes whose instances count as object literals: for each global
/// that holds one, the properties its constructor always sets.
type Classes = HashMap<String, Vec<String>>;

/// Names the runtime itself looks up as globals: a class stored there may
/// be constructed by the runtime too.
const RUNTIME_GLOBALS: &[&str] = &[
    "Array",
    "Object",
    "Promise",
    "Error",
    "TypeError",
    "RangeError",
    "ReferenceError",
    "SyntaxError",
];

/// What the class recognizer knows a value or a local holds.
#[derive(Clone, Copy, PartialEq)]
enum Abs {
    Class,
    /// A new object (the prototype, once the class's `prototype` is set).
    Fresh(ValueId),
    Closure(u32),
    True,
}

/// A class declaration: `cls = new.object` with `__class__` set, followed
/// on its straight-line path by the stores of its `constructor`,
/// `prototype` and the prototype's members, up to `store.global @C, cls`.
/// Returns (C, the constructor's function id) when the class is plain: no
/// `extends`, no prototype accessors, and no use of either object for anything
/// else on the way.
fn class_declaration(func: &IrFunction, start: usize, cls: ValueId) -> Option<(String, u32)> {
    let mut abs: HashMap<ValueId, Abs> = HashMap::from([(cls, Abs::Class)]);
    let mut slots: HashMap<u32, Abs> = HashMap::new();
    let mut ctor = None;
    let mut proto = None;
    let mut block = start;
    // From the top of its block: the prototype is made just before it.
    let mut from = 0;
    let mut seen = HashSet::new();
    loop {
        if !seen.insert(block) {
            return None;
        }
        let b = &func.blocks[block];
        for op in &b.ops[from..] {
            let get = |v: &ValueId| abs.get(v).copied();
            match op {
                IrOp::NewObject(v) if *v != cls => {
                    abs.insert(*v, Abs::Fresh(*v));
                }
                IrOp::NewObject(_) => {}
                IrOp::MakeClosure(d, id, _) => {
                    abs.insert(*d, Abs::Closure(*id));
                }
                IrOp::Const(d, Literal::Boolean(true)) => {
                    abs.insert(*d, Abs::True);
                }
                IrOp::StoreLocal(slot, v) => match get(v) {
                    Some(a) => {
                        slots.insert(*slot, a);
                    }
                    None => {
                        slots.remove(slot);
                    }
                },
                IrOp::LoadLocal(d, slot) => {
                    if let Some(a) = slots.get(slot).copied() {
                        abs.insert(*d, a);
                    }
                }
                IrOp::SetProp(target, name, value) => {
                    let (t, v) = (get(target), get(value));
                    match (t, name.as_str(), v) {
                        (Some(Abs::Class), "__class__", Some(Abs::True)) => {}
                        (Some(Abs::Class), "constructor", Some(Abs::Closure(id))) => {
                            ctor = Some(id);
                        }
                        (Some(Abs::Class), "prototype", Some(Abs::Fresh(p))) => {
                            proto = Some(p);
                        }
                        (Some(Abs::Class), "__proto__", _) => return None,
                        (Some(Abs::Fresh(p)), "constructor", Some(Abs::Class))
                            if proto == Some(p) => {}
                        (Some(Abs::Fresh(p)), name, _) if proto == Some(p) => {
                            // A getter-only property silently drops writes. Even
                            // after `this.x = v`, reading x can expose `this`.
                            if name == "__proto__" || name.contains(':') {
                                return None;
                            }
                            if matches!(v, Some(Abs::Class | Abs::Fresh(_))) {
                                return None;
                            }
                        }
                        (Some(Abs::Class), _, v)
                            if !matches!(v, Some(Abs::Class | Abs::Fresh(_))) => {}
                        _ => {
                            if matches!(t, Some(Abs::Class | Abs::Fresh(_)))
                                || matches!(v, Some(Abs::Class | Abs::Fresh(_)))
                            {
                                return None;
                            }
                        }
                    }
                }
                IrOp::StoreGlobal(name, v) if get(v) == Some(Abs::Class) => {
                    proto?;
                    return Some((name.clone(), ctor?));
                }
                IrOp::Loc(_) => {}
                other => {
                    // The class and the prototype are used for nothing else.
                    if other
                        .uses()
                        .iter()
                        .any(|v| matches!(abs.get(v), Some(Abs::Class | Abs::Fresh(_))))
                    {
                        return None;
                    }
                }
            }
        }
        match b.terminator {
            super::Terminator::Jump(next) => {
                block = func.blocks.iter().position(|x| x.id == next)?;
                from = 0;
            }
            _ => return None,
        }
    }
}

/// The properties the constructor `func` always sets on `this`, when it
/// keeps nothing of `this` and reads only properties it has set: the
/// stores to `this` in its entry block. `None` when it may keep `this`.
fn constructor_props(func: &IrFunction) -> Option<Vec<String>> {
    if func.is_async {
        return None;
    }
    let mut held: HashSet<ValueId> = HashSet::new();
    let mut slots: HashSet<u32> = HashSet::new();
    loop {
        let before = (held.len(), slots.len());
        for op in func.blocks.iter().flat_map(|b| &b.ops) {
            match op {
                IrOp::LoadThis(d) => {
                    held.insert(*d);
                }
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
    // Set in the entry block, in order: a read sees only what is set.
    let mut own: Vec<String> = Vec::new();
    for (b, block) in func.blocks.iter().enumerate() {
        for op in &block.ops {
            match op {
                IrOp::SetProp(t, name, v) => {
                    if held.contains(v) {
                        return None;
                    }
                    if held.contains(t) {
                        if name == "__proto__" || name.contains(':') {
                            return None;
                        }
                        // Set on every path only in the entry block; a
                        // store elsewhere is allowed but proves nothing.
                        if b == 0 && !own.contains(name) {
                            own.push(name.clone());
                        }
                    }
                }
                IrOp::GetProp(_, t, name) if held.contains(t) => {
                    if !own.contains(name) {
                        return None;
                    }
                }
                IrOp::LoadThis(_)
                | IrOp::StoreLocal(..)
                | IrOp::LoadLocal(..)
                | IrOp::Copy(..)
                | IrOp::Move(..)
                | IrOp::Phi(..)
                | IrOp::Loc(_) => {}
                IrOp::Await(_, _) | IrOp::ResumePoint(_) => return None,
                other => {
                    if other.uses().iter().any(|v| held.contains(v)) {
                        return None;
                    }
                }
            }
        }
        // It may return `this` (as every constructor does) or nothing;
        // another object would replace the instance.
        match &block.terminator {
            super::Terminator::Return(Some(v)) if !held.contains(v) => {
                let undefined = func
                    .blocks
                    .iter()
                    .flat_map(|b| &b.ops)
                    .any(|op| matches!(op, IrOp::Const(d, Literal::Undefined) if d == v));
                if !undefined {
                    return None;
                }
            }
            other => {
                if let super::Terminator::Branch(c, _, _) = other
                    && held.contains(c)
                {
                    return None;
                }
            }
        }
    }
    Some(own)
}

/// Every plain class of `module` whose global is used only by `new`.
fn classes_of(module: &IrModule) -> Classes {
    let by_name: HashMap<&str, &IrFunction> = module
        .functions
        .iter()
        .map(|f| (f.name.as_str(), f))
        .collect();
    let mut stores: HashMap<&str, usize> = HashMap::new();
    for op in module
        .functions
        .iter()
        .flat_map(|f| f.blocks.iter().flat_map(|b| &b.ops))
    {
        if let IrOp::StoreGlobal(name, _) = op {
            *stores.entry(name.as_str()).or_default() += 1;
        }
    }
    let mut classes = Classes::new();
    for func in &module.functions {
        for (b, block) in func.blocks.iter().enumerate() {
            for op in &block.ops {
                let IrOp::NewObject(cls) = op else { continue };
                let Some((name, ctor)) = class_declaration(func, b, *cls) else {
                    continue;
                };
                if RUNTIME_GLOBALS.contains(&name.as_str()) || stores.get(name.as_str()) != Some(&1)
                {
                    continue;
                }
                let Some(own) = by_name
                    .get(format!("func_{ctor}").as_str())
                    .and_then(|f| constructor_props(f))
                else {
                    continue;
                };
                classes.insert(name, own);
            }
        }
    }
    // Every load of the global is the callee of a `new`, and nothing else.
    classes.retain(|name, _| {
        module.functions.iter().all(|func| {
            let loads: HashSet<ValueId> = func
                .blocks
                .iter()
                .flat_map(|b| &b.ops)
                .filter_map(|op| match op {
                    IrOp::LoadGlobal(d, n) | IrOp::TypeOfGlobal(d, n) if n == name => Some(*d),
                    _ => None,
                })
                .collect();
            func.blocks.iter().all(|b| {
                !b.terminator.uses().iter().any(|v| loads.contains(v))
                    && b.ops.iter().all(|op| match op {
                        IrOp::Construct(_, _, args) => !args.iter().any(|a| loads.contains(a)),
                        other => !other.uses().iter().any(|v| loads.contains(v)),
                    })
            })
        })
    });
    classes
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
    let global_fns = global_functions(module);
    let borrows = borrows_of(module, &global_fns);
    let classes = classes_of(module);
    for (f, func) in module.functions.iter_mut().enumerate() {
        free_objects(func, f, &globals, &borrows, &classes, &global_fns);
    }
}

/// Insert a `FreeObject` at the end of the block of each object literal
/// or array in `func` that never leaves its block (see the module docs).
/// Globals and calls do not count here: other functions may see them.
pub fn free_dead_objects(func: &mut IrFunction) {
    let none = HashMap::new();
    free_objects(
        func,
        0,
        &none,
        &HashMap::new(),
        &HashMap::new(),
        &HashMap::new(),
    );
}

/// `free_dead_objects` for function number `f` of a module whose globals
/// are named at `globals` and whose functions borrow as `borrows` says.
fn free_objects(
    func: &mut IrFunction,
    f: usize,
    globals: &GlobalSites,
    borrows: &Borrows,
    classes: &Classes,
    global_fns: &GlobalFunctions,
) {
    let literals = literal_props(func, crate::runtime::heap::MAX_INLINE_SLOTS);
    let facts = Facts::of(func, global_fns);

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
                IrOp::Construct(v, callee, _) => {
                    match facts.loaded.get(callee).and_then(|g| classes.get(g)) {
                        Some(names) => (*v, Kind::Object(names)),
                        None => continue,
                    }
                }
                _ => continue,
            };
            let only_here = |place: &Place| match place {
                Place::Local(slot) => local_blocks
                    .get(slot)
                    .is_some_and(|blocks| blocks.len() == 1 && blocks.contains(&b)),
                // A global still points at the value after the free. That
                // is safe only because nothing enumerates the globals table:
                // the only way back to the value is a load by name, and the
                // rules below rule out every load that could see it.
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
    /// held by nothing on normal block exit. A mid-block throw takes the
    /// unwind edge before the free, so that path can still leak.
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

    /// A module that declares `class Point { constructor(x) { this.x = x } }`
    /// and then runs `body`, which may `new Point(...)`. `ctor` is the
    /// constructor's body; value 0 is its parameter and `v(30)` is `this`.
    fn class_module(body: Vec<IrOp>, ctor: Vec<IrOp>, ctor_end: Terminator) -> IrModule {
        // cls = new.object; cls.__class__ = true; cls.constructor = <fn 9>;
        // proto = new.object; cls.prototype = proto; proto.constructor = cls;
        // store.global @Point, cls
        let mut ops = vec![
            IrOp::NewObject(v(20)),
            IrOp::Const(v(21), Literal::Boolean(true)),
            IrOp::SetProp(v(20), "__class__".to_string(), v(21)),
            IrOp::Const(v(22), Literal::Undefined),
            IrOp::MakeClosure(v(23), 9, v(22)),
            IrOp::SetProp(v(20), "constructor".to_string(), v(23)),
            IrOp::NewObject(v(24)),
            IrOp::SetProp(v(20), "prototype".to_string(), v(24)),
            IrOp::SetProp(v(24), "constructor".to_string(), v(20)),
            IrOp::StoreGlobal("Point".to_string(), v(20)),
        ];
        ops.extend(body);

        let mut m = IrModule::new();
        m.functions.push(func(ops, Terminator::Return(None)));
        let mut g = func(ctor, ctor_end);
        g.name = "func_9".to_string();
        g.params.push(("x".to_string(), IrType::Any));
        m.functions.push(g);
        m
    }

    /// `this.x = <param 0>`, the body of `Point`'s constructor.
    fn sets_x() -> Vec<IrOp> {
        vec![
            IrOp::LoadThis(v(30)),
            IrOp::SetProp(v(30), "x".to_string(), v(0)),
        ]
    }

    /// `p = new Point(1); <use p>`, with the instance as `v(5)`.
    fn construct(uses: Vec<IrOp>) -> Vec<IrOp> {
        let mut ops = vec![
            IrOp::LoadGlobal(v(3), "Point".to_string()),
            IrOp::Const(v(4), Literal::Number(1.0)),
            IrOp::Construct(v(5), v(3), vec![v(4)]),
        ];
        ops.extend(uses);
        ops
    }

    #[test]
    fn frees_an_instance_read_through_its_own_field() {
        let body = construct(vec![IrOp::GetProp(v(6), v(5), "x".to_string())]);
        let mut m = class_module(body, sets_x(), Terminator::Return(None));
        free_dead_objects_module(&mut m);
        assert!(module_freed(&m));
    }

    #[test]
    fn keeps_an_instance_read_through_a_field_the_constructor_never_sets() {
        // `p.y` may come from the prototype chain, and a getter there sees `p`.
        let body = construct(vec![IrOp::GetProp(v(6), v(5), "y".to_string())]);
        let mut m = class_module(body, sets_x(), Terminator::Return(None));
        free_dead_objects_module(&mut m);
        assert!(!module_freed(&m));
    }

    #[test]
    fn keeps_an_instance_given_to_a_function_that_stores_it() {
        let mut m = class_module(
            construct(vec![
                IrOp::Const(v(7), Literal::Function(11)),
                IrOp::StoreGlobal("keep".to_string(), v(7)),
                IrOp::LoadGlobal(v(8), "keep".to_string()),
                IrOp::Call(v(9), v(8), vec![v(5)]),
            ]),
            sets_x(),
            Terminator::Return(None),
        );
        let mut keep = func(
            vec![IrOp::StoreGlobal("saved".to_string(), v(0))],
            Terminator::Return(None),
        );
        keep.name = "func_11".to_string();
        keep.params.push(("p".to_string(), IrType::Any));
        m.functions.push(keep);
        free_dead_objects_module(&mut m);
        assert!(!module_freed(&m));
    }

    #[test]
    fn keeps_an_instance_of_a_constructor_that_keeps_this() {
        let ctor = vec![
            IrOp::LoadThis(v(30)),
            IrOp::SetProp(v(30), "x".to_string(), v(0)),
            IrOp::StoreGlobal("registry".to_string(), v(30)),
        ];
        let body = construct(vec![IrOp::GetProp(v(6), v(5), "x".to_string())]);
        let mut m = class_module(body, ctor, Terminator::Return(None));
        free_dead_objects_module(&mut m);
        assert!(!module_freed(&m));
    }

    #[test]
    fn keeps_an_instance_of_a_constructor_that_returns_another_object() {
        // The instance `new` made is thrown away: the value freed would not
        // be the value the program holds.
        let ctor = vec![
            IrOp::LoadThis(v(30)),
            IrOp::SetProp(v(30), "x".to_string(), v(0)),
            IrOp::NewObject(v(31)),
        ];
        let body = construct(vec![IrOp::GetProp(v(6), v(5), "x".to_string())]);
        let mut m = class_module(body, ctor, Terminator::Return(Some(v(31))));
        free_dead_objects_module(&mut m);
        assert!(!module_freed(&m));
    }

    #[test]
    fn keeps_an_instance_whose_class_global_is_read_for_anything_else() {
        // `typeof Point` is a load that is not a `new`: the class may be
        // passed on and constructed somewhere this pass cannot see.
        let mut body = vec![
            IrOp::TypeOfGlobal(v(2), "Point".to_string()),
            IrOp::StoreGlobal("kind".to_string(), v(2)),
        ];
        body.extend(construct(vec![IrOp::GetProp(v(6), v(5), "x".to_string())]));
        let mut m = class_module(body, sets_x(), Terminator::Return(None));
        free_dead_objects_module(&mut m);
        assert!(!module_freed(&m));
    }

    #[test]
    fn frees_an_instance_lent_to_a_function_that_reads_its_own_field() {
        // `dot(new Point(1))`, with `dot` a global holding one function.
        let mut m = class_module(
            construct(vec![
                IrOp::Const(v(7), Literal::Function(11)),
                IrOp::StoreGlobal("dot".to_string(), v(7)),
                IrOp::LoadGlobal(v(8), "dot".to_string()),
                IrOp::Call(v(9), v(8), vec![v(5)]),
            ]),
            sets_x(),
            Terminator::Return(None),
        );
        let mut dot = func(
            vec![IrOp::GetProp(v(1), v(0), "x".to_string())],
            Terminator::Return(Some(v(1))),
        );
        dot.name = "func_11".to_string();
        dot.params.push(("p".to_string(), IrType::Any));
        m.functions.push(dot);
        free_dead_objects_module(&mut m);
        assert!(module_freed(&m));
    }
}
