(function(invoke, listen, emit) {
    "use strict";
    const runtime = chrome.runtime;
    const messages = new Set();
    const installed = new Set();
    const startup = new Set();

    function event(listeners) {
        return {
            addListener(fn) {
                if (typeof fn !== "function") throw new TypeError("Expected a listener function");
                listeners.add(fn);
            },
            removeListener(fn) { listeners.delete(fn); },
            hasListener(fn) { return listeners.has(fn); },
            hasListeners() { return listeners.size !== 0; }
        };
    }

    function fire(listeners, ...args) {
        for (const fn of [...listeners]) {
            try {
                fn(...args);
            } catch (error) {
                console.error(error);
            }
        }
    }

    runtime.onMessage = event(messages);
    runtime.onInstalled = event(installed);
    runtime.onStartup = event(startup);

    listen("installed", event => {
        dispatchEvent(new Event("install"));
        fire(installed, event.payload);
        dispatchEvent(new Event("activate"));
    });
    listen("startup", () => fire(startup));

    listen("message", event => {
        const {id, message, sender} = event.payload;
        let done = false;
        let pending = false;
        function finish(response) {
            if (done) return;
            emit("response", response);
            done = true;
        }
        function respond(value) {
            if (done) return;
            try {
                if (typeof value === "function" || typeof value === "symbol") {
                    throw new TypeError("Could not serialize message");
                }
                finish({id, value: value ?? null});
            } catch (error) {
                finish({id, error: "Could not serialize message"});
            }
        }
        function reject(error, fallback) {
            const reason = error instanceof Error && error.message;
            finish({id, error: typeof reason === "string" && reason ? reason : fallback});
        }
        if (!messages.size) {
            finish({id, error: "Could not establish connection. Receiving end does not exist."});
            return;
        }
        for (const fn of [...messages]) {
            let open = true;
            try {
                const result = fn(message, sender, value => {
                    if (open) respond(value);
                });
                open = result === true;
                if (open) pending = true;
                if (result instanceof Promise) {
                    pending = true;
                    result.then(respond, error => reject(error, "A runtime.onMessage listener's promise rejected without an Error"));
                }
            } catch (error) {
                reject(error, "A runtime.onMessage listener threw an exception");
            }
        }
        if (!pending) finish({id});
    });
})
