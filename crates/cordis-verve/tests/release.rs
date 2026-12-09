//! Disposing a plugin lets go of it: once nothing in JavaScript refers to its closures, the
//! engine does not either, so they are collected — what hot reload needs.
//!
//! Boa as Verve runs it never clears a `WeakRef` (kept objects are not released between jobs),
//! so collection is observed from Rust: each plugin captures a native-data object whose drop
//! counts (the collector drops a dead object's native data when it finalizes it). Every scenario
//! captures that object in a different place the engine holds (the plugin callback itself, a
//! listener, an effect, a service, a child plugin, a fiber-local update listener) and is driven
//! to disposal a different way.

use std::cell::Cell;
use std::path::Path;
use std::rc::Rc;

use boa_engine::object::{FunctionObjectBuilder, JsObject};
use boa_engine::{JsData, NativeFunction, js_string};
use boa_heap::Trace;

thread_local! {
    static COLLECTED: Cell<usize> = const { Cell::new(0) };
    /// Which run's probes count: an earlier runtime's may be finalized during a later run.
    static GENERATION: Cell<u32> = const { Cell::new(0) };
}

#[derive(Trace, JsData)]
struct Probe(#[boa_heap(ignore)] u32);

impl Drop for Probe {
    fn drop(&mut self) {
        if GENERATION.with(Cell::get) == self.0 {
            COLLECTED.with(|collected| collected.set(collected.get() + 1));
        }
    }
}

const PLUGINS: usize = 100;

fn on_big_stack(f: impl FnOnce() + Send + 'static) {
    std::thread::Builder::new()
        .stack_size(64 << 20)
        .spawn(move || {
            verve::set_thread_stack(64 << 20);
            f();
        })
        .unwrap()
        .join()
        .unwrap();
}

fn settle(runtime: &mut verve::Runtime) {
    for _ in 0..20 {
        runtime.run_microtasks();
        runtime.run_due();
    }
}

/// Runs `iteration` `PLUGINS` times, each with a fresh `probe`; answers how many probes were
/// collected once all is disposed.
fn collected(native: bool, iteration: &str) -> usize {
    COLLECTED.with(|collected| collected.set(0));
    GENERATION.with(|generation| generation.set(generation.get() + 1));
    let mut runtime = verve::Runtime::new();
    let specifier = if native {
        cordis_verve::install(&mut runtime).unwrap();
        "cordis".to_owned()
    } else {
        let bundle = Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("../../conformance/node_modules/cordis/index.js")
            .canonicalize()
            .unwrap();
        let text = bundle.to_string_lossy().replace('\\', "/");
        format!(
            "file:///{}",
            text.trim_start_matches("//?/").trim_start_matches('/')
        )
    };
    {
        let context = runtime.context();
        let realm = context.realm().clone();
        let make = FunctionObjectBuilder::new(
            &realm,
            NativeFunction::from_fn_ptr(|_, _, context| {
                let generation = GENERATION.with(Cell::get);
                let probe = Probe(generation);
                Ok(JsObject::from_proto_and_data_in(None, probe, context.heap_mut()).into())
            }),
        )
        .build_in(context.heap_mut());
        context
            .global_object()
            .set(js_string!("makeProbe"), make, false, context)
            .unwrap();
    }
    let source = r#"
        import { Context, Service } from 'SPECIFIER';
        const root = new Context();
        globalThis.root = root;
        class Big extends Service {
            constructor(ctx) { super(ctx, 'big'); }
        }
        const tick = () => new Promise((resolve) => setTimeout(resolve, 0));
        for (let i = 0; i < PLUGINS; i++) {
            const probe = makeProbe();
            ITERATION
        }
        globalThis.size = root.registry.size;
    "#
    .replace("SPECIFIER", &specifier)
    .replace("PLUGINS", &PLUGINS.to_string())
    .replace("ITERATION", iteration);
    let main = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/release-main.mjs");
    let promise = runtime.load_esm(&main, &source).unwrap();
    for _ in 0..100_000 {
        if !matches!(
            promise.state(),
            boa_engine::builtins::promise::PromiseState::Pending
        ) {
            break;
        }
        settle(&mut runtime);
    }
    if let boa_engine::builtins::promise::PromiseState::Rejected(reason) = promise.state() {
        panic!("the script failed: {}", reason.display());
    }
    let size = runtime.eval("size").unwrap();
    assert_eq!(
        size.as_number(),
        Some(0.),
        "every runtime left the registry"
    );
    collect_rounds(&mut runtime, "root.registry.size;");
    COLLECTED.with(Cell::get)
}

/// Verve's collector frees lazily — a few dead objects per allocation — so each round collects,
/// allocates enough to free the last round's dead, and runs `touch`.
fn collect_rounds(runtime: &mut verve::Runtime, touch: &str) {
    for _ in 0..12 {
        runtime.collect_garbage();
        runtime
            .eval(&format!(
                "for (let i = 0; i < 2000; i++) ({{ i }}); {touch}"
            ))
            .unwrap();
        settle(runtime);
    }
}

const SCENARIOS: &[&str] = &[
    // The callback itself, never loaded (its injection is missing).
    "const f = root.plugin({ inject: ['missing'], apply: (ctx) => { probe; } }); await tick(); await f.dispose();",
    // Disposed before its body ran; the body runs after (as upstream's reload does).
    "root.plugin((ctx) => { probe; }).dispose(); await tick();",
    // Loaded, then disposed.
    "const f = root.plugin((ctx) => { probe; }); await f; await f.dispose();",
    // Everything a plugin can register, holding the probe.
    "const f = root.plugin({ name: `p${i}`, apply(ctx) {
        ctx.on('tick', () => probe);
        ctx.effect(() => () => probe);
        ctx.provide(`svc${i}`, { probe });
        ctx.plugin(Big);
        ctx.on('internal/update', (config, noSave, next) => (probe, next()));
        ctx.inject(['big'], () => () => probe);
        return () => probe;
    } });
    await f; f.update({ again: true }); await f; await f.dispose();",
    // Failed while loading.
    "const f = root.plugin(() => { probe; throw new Error('no'); }); await tick(); await f.dispose();",
    // Removed through the registry.
    "const apply = (ctx) => { probe; }; await root.plugin(apply); root.registry.delete(apply); await tick();",
];

#[test]
fn a_disposed_plugin_is_collected() {
    on_big_stack(|| {
        let mut kept = Vec::new();
        for scenario in SCENARIOS {
            let native = collected(true, scenario);
            if native == PLUGINS {
                continue;
            }
            // A plugin that failed is kept by the root logger's buffer (its message holds a
            // `WeakRef` to the fiber, and Boa never clears one) — on the bundle the same.
            let vendored = collected(false, scenario);
            if native < vendored {
                kept.push(format!(
                    "{native}/{PLUGINS} collected (bundle: {vendored}) after: {scenario}"
                ));
            }
        }
        assert!(kept.is_empty(), "{}", kept.join("\n"));
        let live = cordis::stats::stats();
        assert_eq!(
            live.runtimes, 0,
            "no runtime outlives its plugins: {live:?}"
        );
        assert_eq!(live.pending_tasks, 0, "no task is left pending: {live:?}");
    });
}

/// What binding code holds outside the heap is counted as a root, and the count is released
/// when its owner is freed: a `JsObject` captured by a native closure, and one held by a
/// native object's data, are collected once the function and the object are. (On Boa's old
/// collector the release was skipped during a sweep and the captured object stayed rooted for
/// good; `cordis-verve` parked such drops for later, and `boa_heap` needs none of it.)
#[test]
fn what_native_code_holds_is_released_with_its_owner() {
    /// Native data holding a counted root: untraced, as binding handles are.
    #[derive(Trace, JsData)]
    #[allow(dead_code)]
    struct Holder(#[boa_heap(ignore)] Rc<Kept>);
    #[allow(dead_code)]
    struct Kept(JsObject);

    on_big_stack(|| {
        COLLECTED.with(|collected| collected.set(0));
        GENERATION.with(|generation| generation.set(generation.get() + 1));
        let generation = GENERATION.with(Cell::get);
        let mut runtime = verve::Runtime::new();
        {
            let context = runtime.context();
            let realm = context.realm().clone();
            let captured =
                JsObject::from_proto_and_data_in(None, Probe(generation), context.heap_mut());
            let held =
                JsObject::from_proto_and_data_in(None, Probe(generation), context.heap_mut());
            // SAFETY: the closure captures a counted root, which nothing needs to trace.
            let native =
                unsafe { NativeFunction::from_closure(move |_, _, _| Ok(captured.clone().into())) };
            let function = FunctionObjectBuilder::new(&realm, native).build_in(context.heap_mut());
            let holder = JsObject::from_proto_and_data_in(
                None,
                Holder(Rc::new(Kept(held))),
                context.heap_mut(),
            );
            let global = context.global_object();
            global
                .set(js_string!("callback"), function, false, context)
                .unwrap();
            global
                .set(js_string!("holder"), holder, false, context)
                .unwrap();
        }
        collect_rounds(&mut runtime, "typeof callback;");
        assert_eq!(COLLECTED.with(Cell::get), 0, "both are still reachable");
        runtime
            .eval("globalThis.callback = undefined; globalThis.holder = undefined;")
            .unwrap();
        collect_rounds(&mut runtime, "0;");
        assert_eq!(
            COLLECTED.with(Cell::get),
            2,
            "the closure's capture and the native data's root are both released"
        );
    });
}
