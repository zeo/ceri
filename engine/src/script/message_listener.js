(function(invoke, listen, emit) {
    "use strict";
    const messages = new Set();
    const page = emit && typeof document !== "undefined" && location.protocol === "chrome-extension:";
    chrome.runtime.onMessage = {
        addListener(fn) {
            if (typeof fn !== "function") throw new TypeError("Expected a listener function");
            if (page && !messages.size) emit("message.watch", true);
            messages.add(fn);
        },
        removeListener(fn) {
            if (messages.delete(fn) && page && !messages.size) emit("message.watch", false);
        },
        hasListener(fn) { return messages.has(fn); },
        hasListeners() { return messages.size !== 0; }
    };
    if (!listen) return;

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
