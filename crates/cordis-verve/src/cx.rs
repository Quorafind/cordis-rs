//! Reaching Boa's `Context` from inside the engine.
//!
//! Boa hands a native function its `&mut Context` as an argument; the engine, generic over its
//! host, has no parameter for it. Every way into the engine from JavaScript — an op, a promise
//! reaction, a drain job — runs inside [`enter`], which records the context it was given for
//! the length of the call; [`with`] reaches the innermost one.
//!
//! Soundness rests on one rule the binding keeps: a [`with`] closure never re-enters the engine
//! directly. Re-entry goes through JavaScript (a host call), and Boa hands the native it lands
//! in a fresh reborrow, which [`enter`] records on top — so at any moment only the innermost
//! recorded reference is being used.

use std::cell::RefCell;

use boa_engine::Context;
use boa_engine::object::{JsObject, NativeObject};

thread_local! {
    static STACK: RefCell<Vec<*mut Context>> = const { RefCell::new(Vec::new()) };
}

struct Guard;

impl Drop for Guard {
    fn drop(&mut self) {
        STACK.with(|stack| stack.borrow_mut().pop());
    }
}

/// Runs `f` with `context` recorded as the one the engine reaches.
pub(crate) fn enter<R>(context: &mut Context, f: impl FnOnce() -> R) -> R {
    STACK.with(|stack| stack.borrow_mut().push(context as *mut Context));
    let _guard = Guard;
    let result = f();
    cordis::task::request_drain();
    result
}

/// Whether some engine call is in progress on this thread.
pub(crate) fn active() -> bool {
    STACK.with(|stack| !stack.borrow().is_empty())
}

/// Runs `f` with the innermost recorded context.
///
/// # Panics
/// Outside every [`enter`]: the engine was reached without going through the binding.
pub(crate) fn with<R>(f: impl FnOnce(&mut Context) -> R) -> R {
    let pointer = STACK.with(|stack| stack.borrow().last().copied());
    let pointer = pointer.expect("cordis-verve: the engine was reached outside a native call");
    // SAFETY: the pointer was recorded by `enter` from a live `&mut Context` whose frame is
    // still on the stack (the guard pops it before that frame returns), and per the module
    // rule nothing else uses that reference while this closure runs.
    let context = unsafe { &mut *pointer };
    f(context)
}

/// [`with`], or `None` outside every native call.
pub(crate) fn try_with<R>(f: impl FnOnce(&mut Context) -> R) -> Option<R> {
    if !active() {
        return None;
    }
    Some(with(f))
}

// Every object the binding makes is allocated in the context's own heap. Boa's constructors
// that take no heap (`JsObject::with_null_proto()`, `JsObject::from_proto_and_data`,
// `FunctionObjectBuilder::build`) allocate in a thread-local fallback heap that the context's
// collector knows nothing of: after `Context::collect_gc` such an object has lost its
// properties. These three (and `host::make_fn`, for functions) are the binding's only ways
// to make an object.

/// A new ordinary object with `Object.prototype` as its prototype.
pub(crate) fn object(context: &mut Context) -> JsObject {
    let prototype = context.intrinsics().constructors().object().prototype();
    JsObject::with_object_proto_in(prototype, context.heap_mut())
}

/// A new ordinary object with a null prototype.
pub(crate) fn bare_object(context: &mut Context) -> JsObject {
    JsObject::with_null_proto_in(context.heap_mut())
}

/// A new object with a null prototype that carries `data`.
pub(crate) fn native_object<T: NativeObject>(context: &mut Context, data: T) -> JsObject {
    JsObject::from_proto_and_data_in(None, data, context.heap_mut())
}
