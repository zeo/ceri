(function(invoke, listen, emit, os, arch, viewTab) {
    "use strict";
    const runtime = chrome.runtime;
    runtime.getPlatformInfo = function(callback) {
        if (arguments.length > 1 || (callback != null && typeof callback !== "function")) {
            throw new TypeError("Expected an optional callback");
        }
        const info = { arch, os };
        if (arch !== "riscv64" && os !== "android") info.nacl_arch = arch === "arm64" ? "arm" : arch;
        const result = Promise.resolve(info);
        if (callback == null) return result;
        result.then(callback);
    };

    function event(listeners, watch, filter) {
        return {
            addListener(fn, options, extra) {
                if (typeof fn !== "function") throw new TypeError("Expected a listener function");
                const first = listeners.size === 0;
                if (filter) {
                    if (listeners.has(fn)) return;
                    listeners.set(fn, filter(options, extra, arguments.length));
                } else {
                    listeners.add(fn);
                }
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

    function method(name, details, count = 1, nullable = false) {
        return function(...args) {
            const last = args[args.length - 1];
            const callback = typeof last === "function" ? last : null;
            if (callback || last == null) args.pop();
            let payload;
            if (details && args.length <= count) payload = details(...args);
            if (!details && !args.length) payload = null;
            if (payload === undefined) throw new TypeError("Invalid arguments for " + name);
            const result = invoke(name, payload).then(
                value => value === null && !nullable ? undefined : value,
                error => { throw new Error(error.message); }
            );
            if (!callback) return result;
            result.then(
                value => value === undefined ? callback() : callback(value),
                error => fail(name, callback, error)
            );
        };
    }

    function strings(values) {
        if (!Array.isArray(values)) return;
        const copy = [];
        for (const value of values) {
            if (typeof value !== "string") return;
            copy.push(value);
        }
        return Object.setPrototypeOf(copy, null);
    }

    function permissions(input) {
        if (!input || typeof input !== "object" || Array.isArray(input)) return;
        const payload = Object.create(null);
        for (const key of Object.keys(input)) {
            if (key !== "origins" && key !== "permissions") return;
            const values = input[key];
            if (values == null) continue;
            const copy = strings(values);
            if (!copy) return;
            payload[key] = copy;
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

    runtime.openOptionsPage = method("runtime.openOptionsPage");
    runtime.setUninstallURL = method("runtime.setUninstallURL", url =>
        typeof url === "string" && url.length <= 1023 ? url : undefined
    );

    function access(callback) {
        if (arguments.length > 1 || (callback != null && typeof callback !== "function")) {
            throw new TypeError("Expected an optional callback");
        }
        // extension permissions are confined to regular web tabs
        const result = Promise.resolve(false);
        if (callback == null) return result;
        result.then(callback);
    }
    const extension = chrome.extension = {
        inIncognitoContext: false,
        ViewType: { POPUP: "popup", TAB: "tab" },
        isAllowedFileSchemeAccess: access,
        isAllowedIncognitoAccess: access
    };
    if (typeof document !== "undefined") {
        const type = viewTab == null ? "popup" : "tab";
        extension.getViews = function(filter) {
            filter ??= {};
            const ids = [filter.tabId, filter.windowId];
            if (arguments.length > 1 || typeof filter !== "object" || Array.isArray(filter) ||
                    Object.keys(filter).some(key => !["type", "tabId", "windowId"].includes(key)) ||
                    (filter.type != null && !["popup", "tab"].includes(filter.type)) ||
                    ids.some(id => id != null && (!Number.isInteger(id) || id < -2147483648 || id > 2147483647))) {
                throw new TypeError("Invalid arguments for extension.getViews");
            }
            if (filter.type != null && filter.type !== type) return [];
            if (filter.windowId != null && filter.windowId !== -1 && filter.windowId !== 1) return [];
            if (filter.tabId != null && filter.tabId !== -1 && filter.tabId !== viewTab) return [];
            // each extension page has a separate renderer
            return [window];
        };
    }

    const manifest = runtime.getManifest();
    if (manifest.permissions?.includes("privacy")) {
        const keepsPasswords = method("privacy.keepsPasswords");
        // the browser has no built-in payment or address store
        function service(name) {
            function operation(method) {
                return function(details, callback) {
                    const path = "privacy.services." + name + "." + method;
                    const read = method === "get";
                    if (arguments.length > 2 || !details || typeof details !== "object" || Array.isArray(details) ||
                        (callback != null && typeof callback !== "function") ||
                        (read && details.incognito != null && typeof details.incognito !== "boolean") ||
                        (method === "set" && typeof details.value !== "boolean") ||
                        Object.keys(details).some(key => read ? key !== "incognito" :
                            key !== "scope" && !(method === "set" && key === "value"))) {
                        throw new TypeError("Invalid arguments for " + path);
                    }
                    const value = name === "passwordSavingEnabled" ? keepsPasswords : async () => false;
                    const result = read && !details.incognito
                        ? value().then(value => ({ value, levelOfControl: "not_controllable" }))
                        : Promise.reject(new Error(read ? "Private settings are unavailable." : "This setting cannot be changed."));
                    if (!callback) return result;
                    result.then(callback, error => fail(path, callback, error));
                };
            }
            return { get: operation("get"), set: operation("set"), clear: operation("clear"), onChange: event(new Set()) };
        }
        const services = {};
        for (const name of ["autofillAddressEnabled", "autofillCreditCardEnabled", "passwordSavingEnabled"]) {
            services[name] = service(name);
        }
        chrome.privacy = { services };
    }
    chrome.management = {
        getSelf(...args) {
            const callback = args[0];
            if (args.length > 1 || (callback != null && typeof callback !== "function")) {
                throw new TypeError("Invalid arguments for management.getSelf");
            }
            const result = chrome.permissions.getAll().then(access => ({
                id: runtime.id,
                name: manifest.name,
                shortName: manifest.short_name || manifest.name,
                version: manifest.version,
                versionName: manifest.version_name || "",
                description: manifest.description || "",
                homepageUrl: manifest.homepage_url || "",
                optionsUrl: manifest.options_ui?.page || manifest.options_page
                    ? runtime.getURL(manifest.options_ui?.page || manifest.options_page) : "",
                type: "extension",
                installType: "development",
                enabled: true,
                mayDisable: true,
                isApp: false,
                offlineEnabled: manifest.offline_enabled === true,
                permissions: access.permissions,
                hostPermissions: access.origins
            }));
            if (!callback) return result;
            result.then(callback, error => fail("management.getSelf", callback, error));
        }
    };
    if (manifest.manifest_version === 3 && manifest.permissions?.includes("scripting")) {
        function scripts(input) {
            if (!Array.isArray(input)) return;
            const result = [];
            for (const entry of input) {
                if (!entry || typeof entry !== "object" || Array.isArray(entry)) return;
                const copy = Object.create(null);
                for (const key of Object.keys(entry)) {
                    let value = entry[key];
                    if (value == null) continue;
                    if (key === "id") {
                        if (typeof value !== "string") return;
                    } else if (["matches", "excludeMatches", "css", "js"].includes(key)) {
                        value = strings(value);
                        if (!value) return;
                    } else if (["allFrames", "matchOriginAsFallback", "persistAcrossSessions"].includes(key)) {
                        if (typeof value !== "boolean") return;
                    } else if (key === "runAt") {
                        if (!["document_start", "document_end", "document_idle"].includes(value)) return;
                    } else if (key === "world") {
                        if (value !== "MAIN" && value !== "ISOLATED") return;
                    } else return;
                    copy[key] = value;
                }
                if (copy.id === undefined) return;
                result.push(copy);
            }
            return Object.setPrototypeOf(result, null);
        }

        function scriptFilter(input) {
            const filter = Object.create(null);
            if (input == null) return filter;
            if (typeof input !== "object" || Array.isArray(input)) return;
            for (const key of Object.keys(input)) {
                if (key !== "ids") return;
                const ids = input[key];
                if (ids == null) continue;
                filter.ids = strings(ids);
                if (!filter.ids) return;
            }
            return filter;
        }

        function injectionTarget(input) {
            if (!input || typeof input !== "object" || Array.isArray(input)) return;
            const target = Object.create(null);
            for (const key of Object.keys(input)) {
                let value = input[key];
                if (value == null) continue;
                if (key === "tabId") {
                    if (!Number.isInteger(value) || value < -1 || value > 0x7fffffff) return;
                } else if (key === "allFrames") {
                    if (typeof value !== "boolean") return;
                } else if (key === "frameIds") {
                    if (!Array.isArray(value)) return;
                    const ids = [];
                    for (const id of value) {
                        if (tabIdentifier(id) === undefined) return;
                        ids.push(id);
                    }
                    value = Object.setPrototypeOf(ids, null);
                } else if (key === "documentIds") {
                    if (!(value = strings(value))) return;
                } else return;
                target[key] = value;
            }
            if (target.tabId !== undefined) return target;
        }

        function injection(input) {
            if (!input || typeof input !== "object" || Array.isArray(input)) return;
            const payload = Object.create(null);
            for (const key of Object.keys(input)) {
                let value = input[key];
                if (value == null) continue;
                if (key === "target") {
                    if (!(value = injectionTarget(value))) return;
                } else if (key === "world") {
                    if (value !== "MAIN" && value !== "ISOLATED") return;
                } else if (key === "injectImmediately") {
                    if (typeof value !== "boolean") return;
                } else if (key === "func" || key === "function") {
                    if (typeof value !== "function" || payload.func !== undefined) return;
                    payload.func = Function.prototype.toString.call(value);
                    continue;
                } else if (key === "files") {
                    if (!(value = strings(value))) return;
                } else if (key === "args") {
                    if (!Array.isArray(value)) return;
                    const args = [];
                    for (const arg of value) {
                        if (typeof arg === "function" || typeof arg === "symbol") return;
                        args.push(arg);
                    }
                    value = Object.setPrototypeOf(args, null);
                } else return;
                payload[key] = value;
            }
            if (payload.target) return payload;
        }

        chrome.scripting = {
            executeScript: method("scripting.executeScript", injection),
            registerContentScripts: method("scripting.registerContentScripts", scripts),
            updateContentScripts: method("scripting.updateContentScripts", scripts),
            getRegisteredContentScripts: method("scripting.getRegisteredContentScripts", scriptFilter),
            unregisterContentScripts: method("scripting.unregisterContentScripts", scriptFilter)
        };
    }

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

    function tabOptions(input, create) {
        if (!input || typeof input !== "object" || Array.isArray(input)) return;
        const payload = Object.create(null);
        for (const key of Object.keys(input)) {
            const value = input[key];
            if (value == null) continue;
            if (key === "url") {
                if (typeof value !== "string") return;
            } else if (key === "openerTabId" || (create && key === "index")) {
                if (tabIdentifier(value) === undefined) return;
            } else if (create && key === "windowId") {
                if (!Number.isInteger(value) || value < -2 || value > 0x7fffffff) return;
            } else if (["active", "selected", "pinned"].includes(key)
                       || (!create && ["muted", "autoDiscardable"].includes(key))) {
                if (typeof value !== "boolean") return;
            } else return;
            payload[key] = value;
        }
        if (payload.active === undefined && payload.selected !== undefined) payload.active = payload.selected;
        delete payload.selected;
        return payload;
    }

    function updateTab(id, options) {
        if (typeof id === "object" && id !== null && options === undefined) return tabOptions(id, false);
        if (id != null && tabIdentifier(id) === undefined) return;
        const payload = tabOptions(options, false);
        if (payload && id != null) payload.tabId = id;
        return payload;
    }

    function removeTabs(ids) {
        const payload = [];
        for (const id of Array.isArray(ids) ? ids : [ids]) {
            if (tabIdentifier(id) === undefined) return;
            payload.push(id);
        }
        return Object.setPrototypeOf(payload, null);
    }

    function moveTabs(ids, options) {
        const tabs = removeTabs(ids);
        if (!tabs?.length || !options || typeof options !== "object" || Array.isArray(options)) return;
        const payload = Object.create(null);
        payload.tabs = tabs;
        payload.many = Array.isArray(ids);
        for (const key of Object.keys(options)) {
            const value = options[key];
            if (value == null) continue;
            if (key !== "index" && key !== "windowId") return;
            const least = key === "index" ? -1 : -2;
            if (!Number.isInteger(value) || value < least || value > 0x7fffffff) return;
            payload[key] = value;
        }
        if (payload.index !== undefined) return payload;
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

    function sendTabMessage(...args) {
        const callback = typeof args[args.length - 1] === "function" ? args.pop() : null;
        const [id, message, options] = args;
        const invalid = () => { throw new TypeError("Invalid arguments for tabs.sendMessage"); };
        if (args.length < 2 || args.length > 3 || tabIdentifier(id) === undefined) invalid();
        const payload = Object.create(null);
        payload.tabId = id;
        payload.message = message ?? null;
        if (options != null) {
            if (typeof options !== "object" || Array.isArray(options)) invalid();
            for (const key of Object.keys(options)) {
                if (key !== "frameId" && key !== "documentId") invalid();
                const value = options[key];
                if (value == null) continue;
                if (key === "frameId" ? tabIdentifier(value) === undefined : typeof value !== "string") invalid();
                payload[key] = value;
            }
        }
        const result = invoke("tabs.sendMessage", payload);
        if (!callback) return result.then(reply => reply.value);
        result.then(reply => {
            if (Object.hasOwn(reply, "value")) callback(reply.value);
            else fail("tabs.sendMessage", callback, new Error("The message port closed before a response was received."));
        }, error => fail("tabs.sendMessage", callback, error));
    }

    chrome.tabs = {
        TAB_ID_NONE: -1,
        TAB_INDEX_NONE: -1,
        SPLIT_VIEW_ID_NONE: -1,
        query: method("tabs.query", tabQuery),
        get: method("tabs.get", tabIdentifier),
        getCurrent: method("tabs.getCurrent"),
        create: method("tabs.create", options => tabOptions(options, true)),
        update: method("tabs.update", updateTab, 2),
        remove: method("tabs.remove", removeTabs),
        move: method("tabs.move", moveTabs, 2),
        reload: method("tabs.reload", reloadTab, 2),
        sendMessage: sendTabMessage
    };

    const tabEvents = new Map();
    const requestEvents = new Map();
    const navigationEvents = new Map();
    const idleListeners = new Set();
    const windowEvents = new Map();
    function windowTypes(options) {
        const types = options.windowTypes;
        if (types === undefined) return ["normal", "popup"];
        if (!Array.isArray(types) || types.some(type =>
            !["normal", "popup", "panel", "app", "devtools"].includes(type))) {
            throw new TypeError("Invalid window types");
        }
        return !types.length ? ["normal", "popup"] : types;
    }
    function windowQuery(id, options = {}, all = false) {
        if (!Number.isInteger(id) || id < -2 || id > 2147483647 ||
            !options || typeof options !== "object" || Array.isArray(options) ||
            Object.keys(options).some(key => key !== "windowTypes" && key !== "populate") ||
            (options.populate !== undefined && typeof options.populate !== "boolean")) return;
        return { id, all, types: Object.setPrototypeOf([...windowTypes(options)], null), populate: !!options.populate };
    }
    function windowOptions(input, create) {
        if (!input || typeof input !== "object" || Array.isArray(input)) return;
        const payload = Object.create(null);
        for (const key of Object.keys(input)) {
            let value = input[key];
            if (value == null) continue;
            if (["left", "top", "width", "height"].includes(key)) {
                const least = key === "left" || key === "top" ? -0x80000000 : 1;
                if (!Number.isInteger(value) || value < least || value > 0x7fffffff) return;
            } else if (key === "state") {
                if (!["normal", "minimized", "maximized", "fullscreen", "locked-fullscreen"].includes(value)) return;
            } else if (key === "focused" || key === (create ? "incognito" : "drawAttention")) {
                if (typeof value !== "boolean") return;
            } else if (create && key === "url") {
                if (!(value = strings(Array.isArray(value) ? value : [value]))) return;
            } else if (create && key === "tabId") {
                if (tabIdentifier(value) === undefined) return;
            } else if (create && key === "type") {
                if (!["normal", "popup", "panel"].includes(value)) return;
            } else if (create && key === "setSelfAsOpener") {
                if (typeof value !== "boolean") return;
                continue;
            } else return;
            payload[key] = value;
        }
        const sized = ["left", "top", "width", "height"].some(key => key in payload);
        if (sized && payload.state !== undefined && payload.state !== "normal") return;
        return payload;
    }
    function updateWindow(id, options) {
        if (!Number.isInteger(id) || id < -2 || id > 0x7fffffff) return;
        const payload = windowOptions(options, false);
        if (payload) payload.id = id;
        return payload;
    }
    chrome.windows = {
        WINDOW_ID_CURRENT: -2,
        WINDOW_ID_NONE: -1,
        get: method("windows.get", windowQuery, 2),
        getCurrent: method("windows.get", options => windowQuery(-2, options)),
        getLastFocused: method("windows.get", options => windowQuery(-2, options)),
        getAll: method("windows.get", options => windowQuery(-2, options, true)),
        create: method("windows.create", (options = {}) => windowOptions(options, true)),
        update: method("windows.update", updateWindow, 2),
        remove: method("windows.remove", id =>
            Number.isInteger(id) && id >= -2 && id <= 0x7fffffff ? id : undefined
        )
    };
    for (const name of ["onCreated", "onRemoved", "onFocusChanged", "onBoundsChanged"]) {
        const listeners = new Map();
        windowEvents.set(name, listeners);
        chrome.windows[name] = event(listeners, watchTabs, (options = {}) => windowTypes(options));
    }
    listen("windows", event => {
        const [name, detail, type] = event.payload;
        const listeners = windowEvents.get(name);
        if (!listeners?.size) return;
        const matches = [];
        for (const [fn, types] of listeners) {
            if (types.includes(type)) matches.push(fn);
        }
        fire(matches, detail);
    });

    function watchTabs() {
        const names = [];
        for (const [name, listeners] of tabEvents) {
            if (listeners.size) names.push(name);
        }
        for (const listeners of navigationEvents.values()) {
            if (listeners.size) {
                names.push("webNavigation");
                break;
            }
        }
        for (const [name, listeners] of requestEvents) {
            if (listeners.size) names.push(name);
        }
        if (idleListeners.size) names.push("idle");
        for (const listeners of windowEvents.values()) {
            if (listeners.size) {
                names.push("windows");
                break;
            }
        }
        emit("tabs.watch", names);
    }
    for (const name of ["onCreated", "onUpdated", "onMoved", "onActivated", "onHighlighted", "onRemoved",
            "onDetached", "onAttached"]) {
        const listeners = new Set();
        tabEvents.set(name, listeners);
        chrome.tabs[name] = event(listeners, watchTabs);
    }
    listen("tabs", event => {
        const [name, ...args] = event.payload;
        const listeners = tabEvents.get(name);
        if (listeners) fire(listeners, ...args);
    });

    if (manifest.permissions?.includes("idle")) {
        const interval = seconds =>
            Number.isInteger(seconds) && seconds >= 15 && seconds <= 2147483647 ? seconds : undefined;
        chrome.idle = {
            IdleState: { ACTIVE: "active", IDLE: "idle", LOCKED: "locked" },
            queryState: method("idle.queryState", interval),
            setDetectionInterval(seconds) {
                if (arguments.length !== 1 || interval(seconds) === undefined) {
                    throw new TypeError("Invalid arguments for idle.setDetectionInterval");
                }
                invoke("idle.setDetectionInterval", seconds).catch(error => console.error(error.message));
            },
            onStateChanged: event(idleListeners, watchTabs)
        };
        listen("idle", event => fire(idleListeners, event.payload));
    }
    if (manifest.permissions?.includes("declarativeNetRequest") ||
        manifest.permissions?.includes("declarativeNetRequestWithHostAccess")) {
        const api = chrome.declarativeNetRequest = {
            DYNAMIC_RULESET_ID: "_dynamic",
            SESSION_RULESET_ID: "_session",
            MAX_NUMBER_OF_DYNAMIC_RULES: 30000,
            MAX_NUMBER_OF_SESSION_RULES: 5000,
            MAX_NUMBER_OF_REGEX_RULES: 1000,
            MAX_NUMBER_OF_STATIC_RULESETS: 100,
            MAX_NUMBER_OF_ENABLED_STATIC_RULESETS: 50,
            GUARANTEED_MINIMUM_STATIC_RULES: 30000,
            isRegexSupported: method("declarativeNetRequest.isRegexSupported", options),
            getAvailableStaticRuleCount: method("declarativeNetRequest.getAvailableStaticRuleCount"),
            updateEnabledRulesets: method("declarativeNetRequest.updateEnabledRulesets", options),
            getEnabledRulesets: method("declarativeNetRequest.getEnabledRulesets")
        };
        function options(value) {
            if (value && typeof value === "object" && !Array.isArray(value)) return value;
        }
        for (const scope of ["DynamicRules", "SessionRules"]) {
            api["get" + scope] = method("declarativeNetRequest.get" + scope, (value = {}) => options(value));
            api["update" + scope] = method("declarativeNetRequest.update" + scope, options);
        }
    }

    if (manifest.permissions?.includes("webRequest")) {
        const api = chrome.webRequest = {};
        const types = ["main_frame", "sub_frame", "stylesheet", "script", "image", "font", "object",
            "xmlhttprequest", "ping", "csp_report", "media", "websocket", "webtransport", "webbundle", "other"];

        function invalid() {
            throw new TypeError("Invalid webRequest listener filter or options");
        }

        function pattern(value) {
            if (value === "<all_urls>") return () => true;
            if (typeof value !== "string" || value.length > 8192) invalid();
            const match = /^(\*|https?|wss?|ftp|file):\/\/([^/]*)(\/.*)$/.exec(value);
            if (!match) invalid();
            const scheme = match[1];
            let host = match[2].toLowerCase();
            const port = /:(\*|\d+)$/.exec(host);
            if (port) {
                if (Number(port[1]) > 65535) invalid();
                host = host.slice(0, -port[0].length);
            }
            const suffix = host.startsWith("*.");
            if (suffix) host = host.slice(2);
            if ((!host && scheme !== "file") || /[\s@?#]/.test(host) ||
                ((suffix || host !== "*") && host.includes("*"))) invalid();
            const parts = match[3].split("*");
            return url => {
                if (scheme === "*" ? !["http:", "https:"].includes(url.protocol) : scheme + ":" !== url.protocol) return false;
                if (host !== "*" && host !== url.hostname && !(suffix && url.hostname.endsWith("." + host))) return false;
                if (port && port[1] !== "*" && Number(port[1]) !== Number(url.port || (url.protocol === "https:" ? 443 : 80))) return false;
                const path = url.pathname + url.search;
                if (parts.length === 1) return path === parts[0];
                const last = parts[parts.length - 1];
                if (!path.startsWith(parts[0]) || !path.endsWith(last)) return false;
                let start = parts[0].length;
                for (let i = 1; i < parts.length - 1; ++i) {
                    const pos = path.indexOf(parts[i], start);
                    if (pos < 0) return false;
                    start = pos + parts[i].length;
                }
                return start <= path.length - last.length;
            };
        }

        function requestFilter(input, extra = []) {
            if (!input || !Array.isArray(input.urls) || !Array.isArray(extra)) invalid();
            if (Object.keys(input).some(k => !["urls", "types", "tabId", "windowId"].includes(k))) invalid();
            const { tabId, windowId } = input;
            if ([tabId, windowId].some(n => n !== undefined && !Number.isInteger(n))) invalid();
            if (input.types !== undefined && (!Array.isArray(input.types) || input.types.some(t => !types.includes(t)))) invalid();
            const urls = input.urls.map(pattern);
            const resources = input.types?.slice();
            return {
                headers: extra.slice(),
                matches: (info, url) => (tabId === undefined || tabId === info.tabId) &&
                    (windowId === undefined || windowId === 1) &&
                    (!resources || resources.includes(info.type)) && urls.some(test => test(url))
            };
        }

        for (const name of ["onBeforeRequest", "onBeforeSendHeaders", "onSendHeaders", "onHeadersReceived",
                            "onBeforeRedirect", "onResponseStarted", "onCompleted", "onErrorOccurred"]) {
            const listeners = new Map();
            requestEvents.set(name, listeners);
            const options = { EXTRA_HEADERS: "extraHeaders" };
            if (name === "onBeforeSendHeaders" || name === "onSendHeaders") {
                options.REQUEST_HEADERS = "requestHeaders";
            } else if (name !== "onErrorOccurred" && name !== "onBeforeRequest") {
                options.RESPONSE_HEADERS = "responseHeaders";
            }
            api["O" + name.slice(1) + "Options"] = options;
            api[name] = event(listeners, watchTabs, (filter, extra) => {
                const parsed = requestFilter(filter, extra);
                if (parsed.headers.some(key => !Object.values(options).includes(key))) invalid();
                return parsed;
            });
        }
        listen("webRequest", event => {
            const [name, detail] = event.payload;
            const listeners = requestEvents.get(name);
            if (!listeners?.size) return;
            const url = new URL(detail.url);
            for (const [fn, filter] of [...listeners]) {
                if (!filter.matches(detail, url)) continue;
                const info = {...detail};
                for (const key of ["requestHeaders", "responseHeaders"]) {
                    if (!filter.headers.includes(key)) delete info[key];
                    else if (info[key]) info[key] = info[key].map(header => ({...header}));
                }
                fire([fn], info);
            }
        });
    }

    if (manifest.permissions?.includes("webNavigation")) {
        function frame(input, all = false) {
            if (!input || typeof input !== "object" || Array.isArray(input)) return;
            const details = Object.create(null);
            for (const [key, value] of Object.entries(input)) {
                if (key === "documentId" && !all) {
                    if (typeof value !== "string") return;
                } else {
                    if (key !== "tabId" && (all || (key !== "frameId" && key !== "processId"))) return;
                    if (!Number.isInteger(value) || value < -2147483648 || value > 2147483647) return;
                }
                details[key] = value;
            }
            if (!all || details.tabId !== undefined) return details;
        }

        function invalidFilter() {
            throw new TypeError("Could not add listener");
        }

        function condition(key, value) {
            if (key === "schemes") {
                const schemes = strings(value);
                if (!schemes) invalidFilter();
                return url => Array.prototype.includes.call(schemes, url.protocol.slice(0, -1));
            }
            if (key === "ports") {
                if (!Array.isArray(value)) invalidFilter();
                const ports = value.map(item => {
                    const range = Array.isArray(item) ? [...item] : [item, item];
                    if (range.length !== 2 || !range.every(Number.isInteger)) invalidFilter();
                    return range;
                });
                return url => {
                    const port = url.port ? Number(url.port) : url.protocol === "https:" ? 443 : 80;
                    return ports.some(([lo, hi]) => lo <= port && port <= hi);
                };
            }
            if (typeof value !== "string") invalidFilter();
            if (key === "urlMatches" || key === "originAndPathMatches") {
                const expression = new RegExp(value);
                return url => expression.test(key === "urlMatches" ? url.href : url.href.split("?")[0]);
            }
            const parts = /^(url|host|path|query)(Equals|Prefix|Suffix|Contains)$/.exec(key);
            if (!parts) invalidFilter();
            const [, part, match] = parts;
            if (part === "query" && match !== "Contains" && value.startsWith("?")) value = value.slice(1);
            return url => {
                let text = url.href;
                if (part === "host") text = url.hostname;
                if (part === "path") text = url.pathname;
                if (part === "query") text = match === "Contains" ? url.search : url.search.slice(1);
                if (match === "Equals") return text === value;
                if (match === "Prefix") return text.startsWith(value);
                if (match === "Suffix") return text.endsWith(value);
                return text.includes(value);
            };
        }

        function navigationFilter(filter, extra, count) {
            if (count === 1) return null;
            if (!filter || typeof filter !== "object" || Array.isArray(filter)) invalidFilter();
            if (Object.keys(filter).some(key => key !== "url")) invalidFilter();
            if (filter.url === undefined) return null;
            if (!Array.isArray(filter.url)) invalidFilter();
            if (!filter.url.length) return null;
            const rules = filter.url.map(rule => {
                if (!rule || typeof rule !== "object" || Array.isArray(rule)) invalidFilter();
                return Object.entries(rule).map(([key, value]) => condition(key, value));
            });
            return url => rules.some(rule => rule.every(test => test(url)));
        }

        const api = chrome.webNavigation = {
            getFrame: method("webNavigation.getFrame", frame, 1, true),
            getAllFrames: method("webNavigation.getAllFrames", input => frame(input, true), 1, true)
        };
        for (const name of ["onCreatedNavigationTarget", "onBeforeNavigate", "onCommitted",
                            "onDOMContentLoaded", "onCompleted",
                            "onErrorOccurred", "onHistoryStateUpdated", "onReferenceFragmentUpdated"]) {
            const listeners = new Map();
            navigationEvents.set(name, listeners);
            api[name] = event(listeners, watchTabs, navigationFilter);
        }
        listen("webNavigation", event => {
            const [name, detail] = event.payload;
            const listeners = navigationEvents.get(name);
            if (!listeners?.size) return;
            let url;
            const matches = [];
            for (const [fn, filter] of listeners) {
                if (!filter || filter(url ??= new URL(detail.url.split("#")[0]))) matches.push(fn);
            }
            fire(matches, detail);
        });
    }

    if (manifest.permissions?.includes("contextMenus")) {
        const clicks = new Set();
        const contexts = ["action", "all", "audio", "browser_action", "editable", "frame",
            "image", "launcher", "link", "page", "page_action", "selection", "tab", "video"];
        const types = ["checkbox", "normal", "radio", "separator"];
        const enumeration = values => Object.fromEntries(values.map(value => [value.toUpperCase(), value]));
        const validId = id => typeof id === "string" || (Number.isInteger(id) && id >= -2147483648 && id <= 2147483647);
        let nextId = 0;
        function properties(input, create) {
            if (!input || typeof input !== "object" || Array.isArray(input)) return;
            function invalid(reason, key) {
                const signature = create ? "create(contextMenus.CreateProperties createProperties, optional function callback)"
                    : "update([integer|string] id, object updateProperties, optional function callback)";
                const name = create ? "createProperties" : "updateProperties";
                const field = key == null ? "" : "Error at property '" + key + "': ";
                throw new TypeError("Error in invocation of contextMenus." + signature +
                    ": Error at parameter '" + name + "': " + field + reason);
            }
            const item = Object.create(null);
            for (const [key, value] of Object.entries(input)) {
                if (value == null) continue;
                if (key === "title" || (create && key === "id")) {
                    if (typeof value !== "string") {
                        const actual = Number.isInteger(value) ? "integer" : Array.isArray(value) ? "array" : typeof value;
                        invalid("Invalid type: expected string, found " + actual + ".", key);
                    }
                } else if (key === "type") {
                    if (!types.includes(value)) return;
                } else if (key === "parentId") {
                    if (!validId(value)) return;
                } else if (key === "contexts" || key === "targetUrlPatterns" || key === "documentUrlPatterns") {
                    const list = strings(value);
                    if (!list) return;
                    if (key === "contexts") {
                        if (!list.length) invalid("Array must have at least 1 items; found 0.", key);
                        for (let i = 0; i < list.length; i++) {
                            if (!contexts.includes(list[i])) {
                                invalid("Error at index " + i + ": Value must be one of " + contexts.join(", ") + ".", key);
                            }
                        }
                    }
                    item[key] = list;
                    continue;
                } else if (key === "checked" || key === "enabled" || key === "visible") {
                    if (typeof value !== "boolean") return;
                } else if (key === "onclick") {
                    if (typeof value !== "function") return;
                    item.onclick = true;
                    continue;
                } else invalid("Unexpected property: '" + key + "'.");
                item[key] = value;
            }
            return item;
        }
        chrome.contextMenus = {
            ACTION_MENU_TOP_LEVEL_LIMIT: 6,
            ContextType: enumeration(contexts),
            ItemType: enumeration(types),
            create(input, callback) {
                const item = properties(input, true);
                if (!item || arguments.length > 2 || (callback != null && typeof callback !== "function")) {
                    throw new TypeError("Invalid arguments for contextMenus.create");
                }
                nextId++;
                const name = "contextMenus.create";
                invoke(name, item).then(
                    () => { if (callback) callback(); },
                    error => {
                        if (callback) fail(name, callback, error);
                        else console.error("Unchecked runtime.lastError in " + name + ": " + error.message);
                    }
                );
                return item.id ?? nextId;
            },
            update: method("contextMenus.update", (id, input) => {
                const item = properties(input, false);
                if (validId(id) && item) return { id, item };
            }, 2),
            remove: method("contextMenus.remove", id => validId(id) ? id : undefined),
            removeAll: method("contextMenus.removeAll"),
            onClicked: event(clicks)
        };
        listen("contextMenu", event => fire(clicks, event.payload.info, event.payload.tab));
    }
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
        function icon(input) {
            if (!input || typeof input !== "object" || Array.isArray(input)) return;
            let tabId, path, imageData;
            for (const key of Object.keys(input)) {
                if (key === "tabId") tabId = input[key];
                else if (key === "path") path = input[key];
                else if (key === "imageData") imageData = input[key];
                else return;
            }
            const payload = tab(tabId);
            if (!payload) return;
            if (path != null && typeof path !== "string" && typeof path !== "object") return;
            const pixels = imageData != null;
            const source = pixels ? imageData : path;
            if (!pixels && typeof source === "string") {
                payload.paths = Object.setPrototypeOf([source], null);
                return payload;
            }
            if (!source || typeof source !== "object" || Array.isArray(source)) return;
            const single = pixels && "data" in source;
            const keys = single ? ["32"] : Object.keys(source);
            if (!keys.length || keys.length > 16) return;
            const paths = [];
            let closest = Infinity, chosen;
            for (const key of keys) {
                const value = single ? source : source[key];
                const distance = Math.abs(Number(key) - 32);
                if (pixels) {
                    if (!value || typeof value !== "object") return;
                    const {width, height, data} = value;
                    if (!Number.isInteger(width) || !Number.isInteger(height) ||
                        width < 1 || height < 1 || width > 256 || height > 256 ||
                        !data || data.length !== width * height * 4) return;
                    if (!chosen || distance < closest) chosen = {width, height, data};
                } else {
                    if (distance < closest) paths.unshift(String(value));
                    else paths.push(String(value));
                }
                if (distance < closest) closest = distance;
            }
            if (pixels) {
                const {width, height, data} = chosen;
                const bytes = new Uint8ClampedArray(width * height * 4);
                bytes.set(data);
                payload.imageData = Object.assign(Object.create(null), {
                    width, height, data: new Uint8Array(bytes.buffer).toBase64()
                });
            } else {
                payload.paths = Object.setPrototypeOf(paths, null);
            }
            return payload;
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
            setIcon: method("action.setIcon", icon),
            setTitle: method("action.setTitle", details("title")),
            getTitle: method("action.getTitle", query),
        setPopup: method("action.setPopup", details("popup")),
        getPopup: method("action.getPopup", query),
            enable: method("action.enable", tab),
            disable: method("action.disable", tab),
            isEnabled: method("action.isEnabled", tab)
        };
        listen("action.settings", event => fire(userSettings, event.payload));
        listen("action", event => fire(clicks, event.payload));
    }

    if (typeof document !== "undefined") return;
    const installed = new Set();
    const startup = new Set();
    const commands = new Set();

    runtime.onInstalled = event(installed);
    runtime.onStartup = event(startup);
    const updateAvailable = new Set();
    const suspending = new Set();
    const resumed = new Set();
    runtime.onUpdateAvailable = event(updateAvailable);
    runtime.onSuspend = event(suspending);
    runtime.onSuspendCanceled = event(resumed);
    listen("updateAvailable", event => fire(updateAvailable, event.payload));
    listen("suspend", () => fire(suspending));
    listen("suspendCanceled", () => fire(resumed));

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
})
