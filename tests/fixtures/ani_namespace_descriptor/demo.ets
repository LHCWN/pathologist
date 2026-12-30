export namespace demo {
    export native function get(id: string, callback: int, options: int): int;
    export native function get(id: string, options: int): int;
    export native function getSync(id: string, options: int): int;
    export native function getSyncWithUniqueId(uniqueId: int, options: int): int;

    export function run(id: string): int {
        return getSync(id, 0);
    }
}
