(function(invoke, listen, emit) {
    "use strict";
    const runtime = chrome.runtime;

    let watching = false;
    function updateSubscription() {
        const needed = all.event.hasListeners() || local.event.hasListeners() || sync.event.hasListeners();
        if (watching !== needed) {
            watching = needed;
            emit("changed", needed);
        }
    }

    function changed() {
        const listeners = new Set();
        return {
            event: {
                addListener(fn) {
                    if (typeof fn !== "function") throw new TypeError("Expected a listener function");
                    listeners.add(fn);
                    updateSubscription();
                },
                removeListener(fn) {
                    if (listeners.delete(fn)) updateSubscription();
                },
                hasListener(fn) { return listeners.has(fn); },
                hasListeners() { return listeners.size !== 0; }
            },
            fire(...args) {
                for (const fn of [...listeners]) {
                    try {
                        fn(...args);
                    } catch (error) {
                        console.error(error);
                    }
                }
            }
        };
    }

    function fail(name, callback, error) {
        let read = false;
        const lastError = { message: error.message };
        Object.defineProperty(runtime, "lastError", {
            configurable: true,
            get() {
                read = true;
                return lastError;
            }
        });
        try {
            callback();
        } finally {
            delete runtime.lastError;
            if (!read) console.error("Unchecked runtime.lastError in storage." + name + ": " + error.message);
        }
    }

    const keys = value => typeof value === "string" ||
        (Array.isArray(value) && value.every(key => typeof key === "string"));
    const items = value => value !== null && typeof value === "object" && !Array.isArray(value);

    function area(name, onChanged) {
        function method(operation, valid) {
            const fullName = name + "." + operation;
            const command = name === "local" ? operation : fullName;
            return function(...args) {
                const callback = typeof args[args.length - 1] === "function" ? args.pop() : null;
                const arg = args[0] ?? null;
                if (valid ? args.length > 1 || !valid(arg) : args.length > 0) {
                    throw new TypeError("Invalid arguments for storage." + fullName);
                }
                const result = invoke(command, arg).then(value => value === null ? undefined : value);
                if (!callback) return result;
                result.then(
                    value => value === undefined ? callback() : callback(value),
                    error => fail(fullName, callback, error)
                );
            };
        }
        return {
            onChanged,
            get: method("get", arg => arg === null || keys(arg) || items(arg)),
            getKeys: method("getKeys"),
            getBytesInUse: method("getBytesInUse", arg => arg === null || keys(arg)),
            set: method("set", items),
            remove: method("remove", keys),
            clear: method("clear")
        };
    }

    const all = changed();
    const local = changed();
    const sync = changed();
    listen("changed", event => {
        const data = event.payload;
        const wrapped = Object.hasOwn(data, "area") && Object.hasOwn(data, "changes") &&
            (data.area === "local" || data.area === "sync");
        const name = wrapped ? data.area : "local";
        const changes = wrapped ? data.changes : data;
        all.fire(changes, name);
        (name === "sync" ? sync : local).fire(changes);
    });
    chrome.storage = {
        onChanged: all.event,
        local: {
            ...area("local", local.event),
            QUOTA_BYTES: 10485760
        },
        sync: {
            ...area("sync", sync.event),
            QUOTA_BYTES: 102400,
            QUOTA_BYTES_PER_ITEM: 8192,
            MAX_ITEMS: 512,
            MAX_WRITE_OPERATIONS_PER_HOUR: 1800,
            MAX_WRITE_OPERATIONS_PER_MINUTE: 120,
            MAX_SUSTAINED_WRITE_OPERATIONS_PER_MINUTE: 1000000
        }
    };
})
