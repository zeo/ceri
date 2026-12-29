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
            PlatformOs: {
                MAC: "mac", WIN: "win", ANDROID: "android", CROS: "cros", LINUX: "linux", OPENBSD: "openbsd"
            },
            PlatformArch: {
                ARM: "arm", ARM64: "arm64", X86_32: "x86-32", X86_64: "x86-64",
                MIPS: "mips", MIPS64: "mips64", RISCV64: "riscv64"
            },
            PlatformNaclArch: {
                ARM: "arm", X86_32: "x86-32", X86_64: "x86-64", MIPS: "mips", MIPS64: "mips64"
            },
            getVersion() {
                if (arguments.length) throw new TypeError("Expected no arguments");
                return JSON.parse(manifest).version;
            },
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
