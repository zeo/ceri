(function(invoke, listen, emit) {
    "use strict";
    const runtime = chrome.runtime;
    const id = runtime.id;

    function fail(callback, error) {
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
            if (!read) console.error("Unchecked runtime.lastError in runtime.sendMessage: " + error.message);
        }
    }

    function validOptions(options) {
        if (options == null) return true;
        if (typeof options !== "object" || Array.isArray(options)) return false;
        return Object.keys(options).every(key => key === "includeTlsChannelId") &&
            (options.includeTlsChannelId == null || typeof options.includeTlsChannelId === "boolean");
    }

    runtime.sendMessage = function(...args) {
        const callback = typeof args[args.length - 1] === "function" ? args.pop() : null;
        const first = args[0];
        const hasTarget = args.length === 3 || (args.length === 2 && (first == null || typeof first === "string"));
        const target = hasTarget ? args.shift() : id;
        if (!args.length || args.length > 2 || !validOptions(args[1]) ||
            (target != null && typeof target !== "string")) {
            throw new TypeError("Invalid arguments for runtime.sendMessage");
        }
        let result;
        if (invoke && (!target || target === id)) {
            result = invoke("sendMessage", args[0] ?? null);
        } else if (invoke && runtime.onMessageExternal && /^[a-p]{32}$/.test(target)) {
            result = invoke("runtime.sendMessageExternal", {target, message: args[0] ?? null});
        } else {
            result = Promise.reject(new Error("Could not establish connection. Receiving end does not exist."));
        }
        if (!callback) return result.then(reply => reply.value);
        result.then(reply => {
            if (Object.hasOwn(reply, "value")) callback(reply.value);
            else fail(callback, new Error("The message port closed before a response was received."));
        }, error => fail(callback, error));
    };
})
