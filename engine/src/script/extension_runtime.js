((id, manifest, catalog) => {
    const builtIn = {
        "@@extension_id": id,
        "@@ui_locale": "en_US",
        "@@bidi_dir": "ltr",
        "@@bidi_reversed_dir": "rtl",
        "@@bidi_start_edge": "left",
        "@@bidi_end_edge": "right"
    };
    let messages;
    function getMessage(name, substitutions, options) {
        if (typeof name !== "string") throw new TypeError("Expected a message name");
        const values = Array.isArray(substitutions) ? substitutions :
            typeof substitutions === "string" ? [substitutions] : [];
        if (values.length > 9) return;
        const key = name.toLowerCase();
        if (Object.hasOwn(builtIn, key)) return builtIn[key];
        if (!catalog) return "";
        messages ??= JSON.parse(catalog);
        if (!Object.hasOwn(messages, key)) return "";
        let text = messages[key];
        if (options?.escapeLt) text = text.replace(/</g, "&lt;");
        if (!text.includes("$")) return text;
        return text.replace(/\${2,}|\$([\s\S]?)/g, (token, slot) => {
            if (slot === undefined) return token.slice(1);
            const index = Number(slot) - 1;
            return index >= 0 && index < values.length ? String(values[index]) : "";
        });
    }

    globalThis.chrome = {
        runtime: {
            id,
            getManifest() { return JSON.parse(manifest); },
            getURL(path) {
                if (typeof path !== "string") throw new TypeError("Expected a path");
                const base = "chrome-extension://" + id;
                return new URL(base + (path.startsWith("/") ? "" : "/") + path).href;
            }
        },
        i18n: {
            getMessage,
            getUILanguage() { return "en-US"; },
            getAcceptLanguages(callback) {
                const result = Promise.resolve(["en-US", "en"]);
                if (callback == null) return result;
                if (typeof callback !== "function") throw new TypeError("Expected a callback");
                result.then(callback);
            }
        }
    };
})
