# What cordis-rs needs from Verve

Nothing here blocks cordis-rs: each item is worked around in `cordis-verve` (or is a
difference both the vendored bundle and the native module see). They are listed so Verve can
remove the workarounds, in order of how much they matter.

## 1. Untraced `JsValue`s dropped during a sweep stay rooted (Boa) — resolved by `boa_heap`

**What it was.** `boa_gc`'s `Drop for Gc` decremented the reference count only when
`finalizer_safe()`, i.e. not while the collector freed objects (`DropGuard`). That was right for
a traced `Gc` inside a freed object (its target was freed in the same sweep) and wrong for an
*untraced* one: a `JsValue` held by a native-data object, or captured by a
`NativeFunction::from_closure` closure, was dropped during the sweep when its owner was freed,
the decrement was skipped, and the target counted as a root forever — with everything it reaches.
Every disposed Cordis plugin stayed alive that way, and `cordis-verve` worked around it with a
`SweepSafe` wrapper and a graveyard buried at the next native call.

**Why it is gone.** Verve's Boa (`boa_heap`, Verve 0.2) has no `finalizer_safe()`: a `JsObject`
is a counted slot in the heap's global table, and `Drop` releases the count unconditionally
(`boa/core/heap/src/raw/global_slab.rs`, `release_slot`). A dead object's native data and a
native function's closure are dropped by the collector's finalizer phase
(`gc.rs`, `run_finalizers`, after marking and before evacuation), where the same release
applies. `tests/release.rs` (`what_native_code_holds_is_released_with_its_owner`, and the six
plugin scenarios) proves it, and `cordis-verve` carries no workaround.

**What 0.2 asks of a binding instead.** Boa's constructors that take no heap allocate in a
thread-local fallback heap the context does not collect; objects made there lose their
properties at the next collection. A native binding makes every object with the `*_in(heap)`
forms (`JsObject::with_null_proto_in(context.heap_mut())`, `from_proto_and_data_in`,
`FunctionObjectBuilder::build_in`). The compiler does not flag the heapless ones.

## 2. `WeakRef` targets are never released

**What.** Boa keeps a `WeakRef`'s target alive until `ClearKeptObjects` (end of the job), which
Verve's executor never runs, so `new WeakRef(x).deref()` never becomes `undefined` and
`FinalizationRegistry` callbacks never fire.

**Seen as.** Cordis's logger puts `new WeakRef(fiber)` in every message it buffers (the root
logger keeps 1000), so a plugin that *failed* stays alive on Verve — on the vendored bundle and
the native module alike. Leak tests cannot use `WeakRef`, so `tests/release.rs` counts
finalizers of native probes instead.

**Wanted.** Call `Context::clear_kept_objects()` when the microtask queue drains (end of each
turn in `Runtime::run_microtasks`/the job executor).

## 3. A host's builtins with `verve::cli`

**What.** `verve::cli::main` makes its own `Runtime` and offers no hook to define builtins
before the script runs, and its event loop (`alive`, `has_ref_timers`, `network::keeps_alive`)
is private.

**Workaround.** `cordis-harness` (`cordis-run`) re-implements a loop over the public
`run_due`/`run_workers`/`next_due` API, driving until the test runner's promise settles.

**Wanted.** `cli::main_with(args, setup: impl FnOnce(&mut Runtime))`, or a public
`Runtime::keeps_alive()`.

## 4. Capturing and entering the async context natively

**What.** Engine continuations must resume inside the `AsyncLocalStorage` stores their task
was started in (compose-runtime attributes calls through them). The only public way is the JS
`AsyncLocalStorage.snapshot()`: one JS call per spawned task, and a JS call wrapping every later
poll.

**Wanted.** `verve::async_context::{capture(&Context) -> Snapshot, Snapshot::enter(&mut
Context, f)}` (the `hooks::current`/`within` pair, made public).

## 5. Error messages that name the callee

**What.** Calling a non-function throws `TypeError: not a callable function`; V8 says
`ctx.systemPrompt.tools is not a function`.

**Seen as.** compose-runtime's `a loop entry mounted outside its isolated group is refused`
matches `/systemPrompt|tools/` against that message, and fails on Verve with either Cordis.

## 6. `node:test`

Not provided; `cordis-run` brings a stand-in (`crates/cordis-harness/js/testkit.js`) for
`test`/`describe`/`it`, hooks and `mock.fn`, which is all compose-runtime's suites use.
