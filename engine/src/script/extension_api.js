(function(invoke, listen, emit) {
    "use strict";
    const runtime = chrome.runtime;
    function event(listeners, watch) {
        return {
            addListener(fn) {
                if (typeof fn !== "function") throw new TypeError("Expected a listener function");
                const first = listeners.size === 0;
                listeners.add(fn);
                if (first && watch) watch();
            },
            removeListener(fn) {
                if (listeners.delete(fn) && !listeners.size && watch) watch();
            },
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
            if (!read) console.error("Unchecked runtime.lastError in " + name + ": " + error.message);
        }
    }

    function method(name, details, count = 1) {
        return function(...args) {
            const last = args[args.length - 1];
            const callback = typeof last === "function" ? last : null;
            if (callback || last == null) args.pop();
            let payload;
            if (details && args.length <= count) payload = details(...args);
            if (!details && !args.length) payload = null;
            if (payload === undefined) throw new TypeError("Invalid arguments for " + name);
            const result = invoke(name, payload).then(value => value === null ? undefined : value);
            if (!callback) return result;
            result.then(
                value => value === undefined ? callback() : callback(value),
                error => fail(name, callback, error)
            );
        };
    }

    function permissions(input) {
        if (!input || typeof input !== "object" || Array.isArray(input)) return;
        const payload = Object.create(null);
        for (const key of Object.keys(input)) {
            if (key !== "origins" && key !== "permissions") return;
            const values = input[key];
            if (values == null) continue;
            if (!Array.isArray(values)) return;
            const copy = [];
            for (const value of values) {
                if (typeof value !== "string") return;
                copy.push(value);
            }
            payload[key] = Object.setPrototypeOf(copy, null);
        }
        return payload;
    }

    const added = new Set();
    const removed = new Set();
    chrome.permissions = {
        getAll: method("permissions.getAll"),
        contains: method("permissions.contains", permissions),
        request: method("permissions.request", permissions),
        remove: method("permissions.remove", permissions),
        onAdded: event(added),
        onRemoved: event(removed)
    };
    listen("permissions.added", event => fire(added, event.payload));
    listen("permissions.removed", event => fire(removed, event.payload));

    const manifest = runtime.getManifest();
    if (manifest.permissions?.includes("alarms")) {
        const listeners = new Set();
        function alarmName(name) {
            if (name == null) return "";
            if (typeof name === "string") return name;
        }

        function alarm(name, input) {
            if (arguments.length === 1) { input = name; name = undefined; }
            if (!input || typeof input !== "object" || Array.isArray(input)) return;
            const payload = Object.create(null);
            if (name != null) {
                if (typeof name !== "string") return;
                payload.name = name;
            }
            const info = Object.create(null);
            for (const key of Object.keys(input)) {
                const value = input[key];
                if (key === "name") {
                    if (value != null && typeof value !== "string") return;
                } else if (key === "persistAcrossSessions") {
                    if (value != null && typeof value !== "boolean") return;
                } else if (key === "when" || key === "delayInMinutes" || key === "periodInMinutes") {
                    if (value != null && !Number.isFinite(value)) return;
                } else return;
                if (value != null) info[key] = value;
            }
            payload.info = info;
            return payload;
        }

        chrome.alarms = {
            create: method("alarms.create", alarm, 2),
            clear: method("alarms.clear", alarmName),
            clearAll: method("alarms.clearAll"),
            get: method("alarms.get", alarmName),
            getAll: method("alarms.getAll"),
            onAlarm: event(listeners)
        };
        listen("alarm", event => fire(listeners, event.payload));
    }

    function tabQuery(input) {
        if (!input || typeof input !== "object" || Array.isArray(input)) return;
        const payload = Object.create(null);
        for (const key of Object.keys(input)) {
            const value = input[key];
            if (value == null) continue;
            if (key === "url" && Array.isArray(value)) {
                const urls = [];
                for (const url of value) {
                    if (typeof url !== "string") return;
                    urls.push(url);
                }
                payload.url = Object.setPrototypeOf(urls, null);
                continue;
            }
            if (key === "url" || key === "title") {
                if (typeof value !== "string") return;
            } else if (key === "status") {
                if (!["unloaded", "loading", "complete"].includes(value)) return;
            } else if (key === "windowType") {
                if (!["normal", "popup", "panel", "app", "devtools", "custom-tab"].includes(value)) return;
            } else if (["groupId", "index", "splitViewId", "windowId"].includes(key)) {
                const min = key === "windowId" ? -2 : key === "index" ? 0 : -1;
                if (!Number.isInteger(value) || value < min || value > 0x7fffffff) return;
            } else if (["active", "audible", "autoDiscardable", "currentWindow", "discarded",
                        "frozen", "highlighted", "lastFocusedWindow", "muted", "pinned"].includes(key)) {
                if (typeof value !== "boolean") return;
            } else return;
            payload[key] = value;
        }
        return payload;
    }

    function tabIdentifier(id) {
        if (Number.isInteger(id) && id >= 0 && id <= 0x7fffffff) return id;
    }

    function reloadTab(id, options) {
        if (typeof id === "object" && id !== null && options === undefined) {
            options = id;
            id = undefined;
        }
        const payload = Object.create(null);
        if (id != null) {
            if (tabIdentifier(id) === undefined) return;
            payload.tabId = id;
        }
        if (options != null) {
            if (typeof options !== "object" || Array.isArray(options)) return;
            if (Object.keys(options).some(key => key !== "bypassCache")) return;
            const bypass = options.bypassCache;
            if (bypass != null) {
                if (typeof bypass !== "boolean") return;
                payload.bypassCache = bypass;
            }
        }
        return payload;
    }

    chrome.tabs = {
        TAB_ID_NONE: -1,
        TAB_INDEX_NONE: -1,
        SPLIT_VIEW_ID_NONE: -1,
        query: method("tabs.query", tabQuery),
        get: method("tabs.get", tabIdentifier),
        getCurrent: method("tabs.getCurrent"),
        reload: method("tabs.reload", reloadTab, 2)
    };

    const tabEvents = new Map();
    function watchTabs() {
        const names = [];
        for (const [name, listeners] of tabEvents) {
            if (listeners.size) names.push(name);
        }
        emit("tabs.watch", names);
    }
    for (const name of ["onCreated", "onUpdated", "onMoved", "onActivated", "onHighlighted", "onRemoved"]) {
        const listeners = new Set();
        tabEvents.set(name, listeners);
        chrome.tabs[name] = event(listeners, watchTabs);
    }
    listen("tabs", event => {
        const [name, ...args] = event.payload;
        const listeners = tabEvents.get(name);
        if (listeners) fire(listeners, ...args);
    });

    const action = manifest.action;
    if (action && typeof action === "object" && !Array.isArray(action)) {
        const clicks = new Set();
        const userSettings = new Set();
        function tab(tabId) {
            const payload = Object.create(null);
            if (tabId != null) {
                if (tabIdentifier(tabId) === undefined) return;
                payload.tabId = tabId;
            }
            return payload;
        }

        function details(field) {
            return input => {
                if (!input || typeof input !== "object" || Array.isArray(input)) return;
                // copy once so getters and toJSON cannot change the validated request
                let tabId, value;
                for (const key of Object.keys(input)) {
                    if (key === "tabId") tabId = input[key];
                    else if (key === field) value = input[key];
                    else return;
                }
                const payload = tab(tabId);
                if (!payload || !field || (field === "text" && value === undefined)) return payload;
                if (field === "color" && Array.isArray(value)) {
                    if (value.length !== 4) return;
                    const rgba = [value[0], value[1], value[2], value[3]];
                    if (!rgba.every(n => Number.isInteger(n) && n >= 0 && n <= 255)) return;
                    value = Object.setPrototypeOf(rgba, null);
                } else if (typeof value !== "string" && !(field === "text" && value === null)) {
                    return;
                }
                payload[field] = value;
                return payload;
            };
        }
        const query = details();
        const color = details("color");
        chrome.action = {
            onClicked: event(clicks),
            onUserSettingsChanged: event(userSettings),
            getUserSettings: method("action.getUserSettings"),
            setBadgeText: method("action.setBadgeText", details("text")),
            getBadgeText: method("action.getBadgeText", query),
            setBadgeBackgroundColor: method("action.setBadgeBackgroundColor", color),
            getBadgeBackgroundColor: method("action.getBadgeBackgroundColor", query),
            setBadgeTextColor: method("action.setBadgeTextColor", color),
            getBadgeTextColor: method("action.getBadgeTextColor", query),
            setTitle: method("action.setTitle", details("title")),
            getTitle: method("action.getTitle", query),
            enable: method("action.enable", tab),
            disable: method("action.disable", tab),
            isEnabled: method("action.isEnabled", tab)
        };
        listen("action.settings", event => fire(userSettings, event.payload));
        if (!action.default_popup) listen("action", event => fire(clicks, event.payload));
    }

    if (typeof document !== "undefined") return;
    const messages = new Set();
    const installed = new Set();
    const startup = new Set();
    const commands = new Set();

    runtime.onMessage = event(messages);
    runtime.onInstalled = event(installed);
    runtime.onStartup = event(startup);

    chrome.commands = {
        onCommand: event(commands),
        getAll: method("commands.getAll")
    };
    listen("command", event => fire(commands, event.payload.name, event.payload.tab));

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
