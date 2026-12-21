export function runNapi() {
    globalThis.Panda = globalThis.requireNapi("ets_interop_js_napi", true);
    return globalThis.Panda.createRuntime({});
}
export function overwritten() {
    globalThis.Panda = globalThis.requireNapi("ets_interop_js_napi", true);
    globalThis.Panda = otherFactory();
    return globalThis.Panda.createRuntime({});
}
export function conditional() {
    if (flag) globalThis.Panda = globalThis.requireNapi("ets_interop_js_napi", true);
    return globalThis.Panda.createRuntime({});
}
