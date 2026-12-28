(function(invoke, listen, emit) {
    "use strict";
    const runtime = chrome.runtime;

    let watching = false;
    function updateSubscription() {
        const needed = all.event.hasListeners() || local.event.hasListeners();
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
            if (!read) console.error("Unchecked runtime.lastError in storage.local." + name + ": " + error.message);
        }
    }

    function method(name, valid) {
        return function(...args) {
            const callback = typeof args[args.length - 1] === "function" ? args.pop() : null;
            const arg = args[0] ?? null;
            if (valid ? args.length > 1 || !valid(arg) : args.length > 0) {
                throw new TypeError("Invalid arguments for storage.local." + name);
            }
            const result = invoke(name, arg).then(value => value === null ? undefined : value);
            if (!callback) return result;
            result.then(
                value => value === undefined ? callback() : callback(value),
                error => fail(name, callback, error)
            );
        };
    }

    const keys = value => typeof value === "string" ||
        (Array.isArray(value) && value.every(key => typeof key === "string"));
    const items = value => value !== null && typeof value === "object" && !Array.isArray(value);
    const all = changed();
    const local = changed();
    listen("changed", event => {
        all.fire(event.payload, "local");
        local.fire(event.payload);
    });
    chrome.storage = {
        onChanged: all.event,
        local: {
            QUOTA_BYTES: 10485760,
            get: method("get", arg => arg === null || keys(arg) || items(arg)),
            getKeys: method("getKeys"),
            getBytesInUse: method("getBytesInUse", arg => arg === null || keys(arg)),
            set: method("set", items),
            remove: method("remove", keys),
            clear: method("clear"),
            onChanged: local.event
        }
    };
})
