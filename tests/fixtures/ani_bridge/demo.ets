export namespace demo {
    export native function nativeEcho(value: int): int;

    export function run(value: int): int {
        return nativeEcho(value);
    }
}
