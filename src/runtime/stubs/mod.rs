//! Runtime stubs callable from native-compiled code
//!
//! These `extern "C"` functions are the runtime of Oite's native backends.
//! The Cranelift JIT calls them in-process; LLVM AOT binaries link them from
//! the static library that `build.rs` compiles from these same files. Keeping
//! the semantics here, instead of in each backend, is what makes the two
//! backends agree.
//!
//! The calling convention is:
//! - All values are passed and returned as `u64` (NaN-boxed `OtValue`).
//! - Every function value, compiled or built in, has the signature
//!   `extern "C" fn(this: u64, argv: *const u64, argc: usize) -> u64`
//!   (see `heap::NativeFn`). Missing arguments read as `undefined`.
//! - Names (properties, globals) are passed as a UTF-8 pointer and length.

use super::abi::{EXCEPTION_BITS, OtValue, UNBOUND_BITS};
use super::builtins;
use super::collection;
use super::heap::{
    HeapPtr, INLINE_SLOTS, MAX_INLINE_SLOTS, NativeArray, NativeCollection, NativeFn,
    NativeFunction, NativeIterator, NativeObject, NativeString, ObjectHeader, ObjectKind, heap,
};
use super::object::atom::{self, Atom, Role};
use super::object::ic::{self, PropCache};
use super::object::object;
use super::object::shape::{self, ACCESSOR};
use std::cell::RefCell;
use std::collections::HashMap;
use std::io::Write;

mod async_fns;
mod builtin_fns;
mod calls;
mod classes;
mod collections;
mod exceptions;
mod fs;
mod functions;
mod globals;
mod inspect;
mod objects;
mod operators;
mod promises;
mod prop_ic;
mod values;

pub use async_fns::*;
pub use builtin_fns::*;
pub use calls::*;
pub use classes::*;
pub use collections::*;
pub use exceptions::*;
// Not in the runtime ABI table: nothing in `oitec` itself calls these.
#[allow(unused_imports)]
pub use fs::*;
pub use functions::*;
pub use globals::*;
pub use inspect::*;
pub use objects::*;
pub use operators::*;
pub use promises::*;
pub use prop_ic::*;
pub use values::*;

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_console_log() {
        ot_console_log(OtValue::number(42.0).to_bits());
        ot_console_log(OtValue::boolean(true).to_bits());
        ot_console_log(OtValue::null().to_bits());
    }

    #[test]
    fn test_arithmetic_stubs() {
        let a = OtValue::number(10.0).to_bits();
        let b = OtValue::number(3.0).to_bits();

        assert_eq!(OtValue::from_bits(ot_add_any(a, b)).as_number(), Some(13.0));
        assert_eq!(OtValue::from_bits(ot_sub_any(a, b)).as_number(), Some(7.0));
        assert_eq!(OtValue::from_bits(ot_mul_any(a, b)).as_number(), Some(30.0));

        let div = OtValue::from_bits(ot_div_any(a, b)).as_number().unwrap();
        assert!((div - 3.333333).abs() < 0.001);
    }

    #[test]
    fn test_object_property() {
        let obj_bits = ot_alloc_object();
        assert!(!OtValue::from_bits(obj_bits).is_undefined());

        let key = "foo";
        let value = OtValue::number(42.0).to_bits();

        ot_set_prop(obj_bits, key.as_ptr(), key.len(), value);
        let retrieved = ot_get_prop(obj_bits, key.as_ptr(), key.len());

        assert_eq!(OtValue::from_bits(retrieved).as_number(), Some(42.0));
    }

    /// `s[i]`: the element path reads characters, counting Unicode scalar
    /// values as the rest of the string surface does (#133), and gives
    /// `undefined` for every key that is not a character index.
    #[test]
    fn test_string_index() {
        let at = |s: &str, i: f64| {
            let v = ot_alloc_string(s.as_ptr(), s.len());
            let got = OtValue::from_bits(ot_get_index(v, OtValue::number(i).to_bits()));
            as_str(got).map(str::to_string)
        };

        assert_eq!(at("abc", 0.0), Some("a".into()));
        assert_eq!(at("abc", 2.0), Some("c".into()));
        // Multi-byte characters are one character each, not one per byte.
        assert_eq!(at("héllo", 1.0), Some("é".into()));
        assert_eq!(at("héllo", 4.0), Some("o".into()));
        assert_eq!(at("a😀b", 1.0), Some("😀".into()));
        assert_eq!(at("a😀b", 2.0), Some("b".into()));
        // Past the end, negative, and fractional: no character.
        assert_eq!(at("abc", 3.0), None);
        assert_eq!(at("héllo", 5.0), None);
        assert_eq!(at("abc", -1.0), None);
        assert_eq!(at("abc", 1.5), None);
        assert_eq!(at("", 0.0), None);
    }
}
