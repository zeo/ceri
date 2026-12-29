(function(invoke, listen) {
    "use strict";
    const runtime = chrome.runtime;
    const missing = "Could not establish connection. Receiving end does not exist.";
    const ports = new Map();
    const connections = new Set();
    let next = 0;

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
            try { fn(...args); } catch (error) { console.error(error); }
        }
    }

    function finish(state, reason) {
        if (!ports.delete(state.id)) return;
        state.queue.length = 0;
        if (state.closed) return;
        state.closed = true;
        if (!reason) {
            fire(state.disconnects, state.port);
            return;
        }
        let read = false;
        const error = {message: reason};
        Object.defineProperty(runtime, "lastError", {
            configurable: true,
            get() { read = true; return error; }
        });
        try {
            fire(state.disconnects, state.port);
        } finally {
            delete runtime.lastError;
            if (!read) console.error("Unchecked runtime.lastError: " + reason);
        }
    }

    function disconnect(state) {
        invoke("port.disconnect", {id:state.id}).catch(error => console.error(error));
    }

    function flush(state) {
        if (!ports.has(state.id)) return;
        while (state.ready && state.queue.length && state.inFlight < 16) {
            const text = state.queue.shift();
            if (text === null) {
                ports.delete(state.id);
                disconnect(state);
                return;
            }
            state.inFlight++;
            invoke("port.post", {id:state.id, message:JSON.parse(text)}).then(() => {
                state.inFlight--;
                state.bytes -= text.length;
                flush(state);
            }, error => {
                state.inFlight--;
                if (!ports.has(state.id)) return;
                disconnect(state);
                finish(state, error.message);
            });
        }
    }

    function make(id, name, sender) {
        const messages = new Set();
        const disconnects = new Set();
        const state = {id, disconnects, messages, closed:false, ready:id < 0, queue:[], inFlight:0, bytes:0};
        const port = {
            name, sender, onMessage:event(messages), onDisconnect:event(disconnects),
            postMessage(message) {
                if (state.closed) throw new Error("Attempting to use a disconnected port object");
                if (!arguments.length) throw new TypeError("Insufficient number of arguments.");
                let text;
                try { text = JSON.stringify(message === undefined ? null : message); }
                catch (error) { throw new Error("Could not serialize message."); }
                if (text === undefined) throw new Error("Could not serialize message.");
                if (text.length > 4194304 || state.bytes + text.length > 8388608 || state.queue.length >= 1024) {
                    throw new Error("Extension message queue full.");
                }
                state.bytes += text.length;
                state.queue.push(text);
                flush(state);
            },
            disconnect() {
                if (state.closed) return;
                state.closed = true;
                state.queue.push(null);
                flush(state);
            }
        };
        state.port = port;
        ports.set(id, state);
        return state;
    }

    function invalid(tabs, reason = "No matching signature.") {
        const signature = tabs ? "tabs.connect(integer tabId, optional object connectInfo)"
            : "runtime.connect(optional string extensionId, optional object connectInfo)";
        throw new TypeError("Error in invocation of " + signature + ": " + reason);
    }

    function kind(value) {
        if (Number.isInteger(value) && value >= -2147483648 && value <= 2147483647) return "integer";
        return Array.isArray(value) ? "array" : typeof value;
    }

    function connect(options, tabId, target) {
        const tabs = tabId !== undefined;
        options = options ?? {};
        if (kind(options) !== "object") invalid(tabs);
        const fields = tabs ? {name:"string", frameId:"integer", documentId:"string"}
            : {name:"string", includeTlsChannelId:"boolean"};
        const args = {name:""};
        if (tabs) args.tabId = tabId;
        const fail = reason => invalid(tabs, "Error at parameter 'connectInfo': " + reason);
        for (const key of Object.keys(options)) {
            if (!Object.hasOwn(fields, key)) fail("Unexpected property: '" + key + "'.");
            const value = options[key];
            if (value == null) continue;
            const field = "Error at property '" + key + "': ";
            const actual = kind(value);
            if (actual !== fields[key]) {
                fail(field + "Invalid type: expected " + fields[key] + ", found " + actual + ".");
            }
            if (key === "frameId" && value < 0) fail(field + "Value must be at least 0.");
            if (key !== "includeTlsChannelId" && (key !== "documentId" || value)) args[key] = value;
        }
        if (target && target !== runtime.id && !/^[a-pA-P]{32}$/.test(target)) {
            invalid(false, "Invalid extension id: '" + target + "'");
        }
        const id = ++next;
        args.id = id;
        const state = make(id, args.name, undefined);
        const opened = !invoke || (target && target !== runtime.id)
            ? Promise.reject(new Error(missing))
            : invoke("port.connect", args);
        opened.then(() => {
            state.ready = true;
            flush(state);
        }, error => finish(state, error.message));
        return state.port;
    }

    runtime.onConnect = event(connections);
    runtime.connect = function(...args) {
        let target = null;
        if (typeof args[0] === "string" || (args[0] == null && args.length === 2)) target = args.shift();
        if (args.length > 1) invalid(false);
        return connect(args[0], undefined, target);
    };
    if (chrome.tabs) chrome.tabs.connect = function(tabId, options) {
        if (kind(tabId) !== "integer" || arguments.length > 2) invalid(true);
        if (tabId < 0) invalid(true, "Error at parameter 'tabId': Value must be at least 0.");
        return connect(options, tabId);
    };
    if (!listen) return;
    listen("port", event => {
        const packet = event.payload;
        if (packet.reset) {
            for (const state of ports.values()) {
                state.closed = true;
                state.queue.length = 0;
            }
            ports.clear();
            return;
        }
        const {id} = packet;
        if (packet.open) {
            if (!connections.size) {
                invoke("port.decline", {id}).catch(error => console.error(error));
                return;
            }
            const state = make(id, packet.name, packet.sender);
            fire(connections, state.port);
            return;
        }
        const state = ports.get(id);
        if (!state || state.closed) return;
        if (packet.disconnect) finish(state, packet.error);
        else fire(state.messages, packet.message, state.port);
    });
})
