// generates engine/src/script/intl/locale_texts.bin, the texts Intl writes in each language,
// measured from the ICU inside node (a build with full ICU data) and the CLDR plural rules
//
//     node engine/tools/locale_texts.mjs <output .bin file>
//
// the file is one line of index, "language start length start length;..." with positions
// counted from the end of that line, then the zlib streams it points at: for each language one
// of formats and one of names. a stream holds sections, "@tag tag..." and then a key, a tab and
// a value on each line; a regional section holds only what differs from the language's own,
// which comes first. values hold their fields apart with U+001F

import { deflateSync } from "node:zlib";
import { writeFileSync } from "node:fs";

const CLDR = `${process.versions.cldr.split(".")[0]}.0.0`;
const SUPPLEMENTAL = `https://raw.githubusercontent.com/unicode-org/cldr-json/${CLDR}/cldr-json/cldr-core/supplemental/`;
const LANGUAGES = `en de fr es it pt nl ru uk pl cs sk sv da nb no fi hu ro bg hr sr bs sl mk el tr he ar fa
hi bn mr gu ta te kn ml pa ur ne si th vi id ms ja ko zh lt lv et ca gl eu fil sw af am az be hy ka kk
is ga cy sq uz mn km lo my`.split(/\s+/);
const SCRIPTS = ["", "Latn", "Cyrl", "Hans", "Hant"];
const STYLES = ["long", "short", "narrow"];
const UNITS = Intl.supportedValuesOf("unit");
const COMPOUNDS = ["kilometer-per-hour", "mile-per-hour", "meter-per-second", "mile-per-gallon", "liter-per-kilometer"];
const RELATIVE = ["second", "minute", "hour", "day", "week", "month", "quarter", "year"];
const FIELDS = ["era", "year", "quarter", "month", "weekOfYear", "weekday", "day", "dayPeriod", "hour", "minute", "second", "timeZoneName"];
const COUNTS = ["zero", "one", "two", "few", "many", "other"];
const SAMPLES = [1, 2, 3, 5, 0, 4, 6, 7, 8, 10, 11, 20, 21, 22, 25, 100, 101, 102, 1000000, 1.5, 0.5, 0.1, 1.1, 2.1];
const SEPARATOR = "\u001f";
const upper = [..."ABCDEFGHIJKLMNOPQRSTUVWXYZ"];
const pairs = upper.flatMap(a => upper.map(b => a + b));

const named = (type, codes) => {
  const names = new Intl.DisplayNames("en", { type, fallback: "none" });
  return codes.filter(code => {
    try {
      return names.of(code) !== undefined;
    } catch {
      return false;
    }
  });
};
const lower = pairs.map(pair => pair.toLowerCase());
const letters = upper.map(letter => letter.toLowerCase());
const canonical = code => Intl.getCanonicalLocales(code)[0] === code;
const languageCodes = named("language", [...lower, ...lower.flatMap(pair => letters.map(letter => pair + letter))].filter(canonical));
const regionCodes = named("region", [...pairs, ...Array.from({ length: 1000 }, (_, n) => String(n).padStart(3, "0"))]);
const scriptCodes = named("script", upper.flatMap(a => lower.flatMap(b => letters.map(c => a + b + c))));
const currencyCodes = named("currency", pairs.flatMap(pair => upper.map(letter => pair + letter)));
const calendarCodes = Intl.supportedValuesOf("calendar");
// the languages CLDR names a script's or a region's form of
const dialects = "ar az de en es fa fr hi ku nds nl pt ro sr sw zh".split(" ").flatMap(language =>
  ["Hans", "Hant", "Latn", "Cyrl", "Arab", ...regionCodes].map(rest => `${language}-${rest}`)).filter(canonical);

const variantCodes = `1606nict 1694acad 1901 1959acad 1994 1996 abl1943 akuapem alalc97 aluku ao1990 aranes arevela arevmda asante auvern baku1926 balanka barla basiceng bauddha biscayan biske bohoric boont bornholm cisaup colb1945 cornu creiss dajnko ekavsk emodeng fonipa fonnapa fonupa fonxsamp gallo gascon grclass grital grmistr hepburn heploc hognorsk hsistemo ijekavsk itihasa ivanchov jauer jyutping kkcor kociewie kscor laukika lemosin lengadoc lipaw luna1918 metelko monoton ndyuka nedis newfound nicard njiva nulik osojs oxendict pahawh2 pahawh3 pahawh4 pamaka peano petr1708 pinyin polyton posix provenc puter rigik rozaj rumgr scotland scouse simple solba sotav spanglis surmiran sursilv sutsilv tarask tongyong tunumiit uccor ucrcor ulster unifon vaidika valencia vallader vecdruka vivaraup wadegile xsistemo`.split(" ");

const isNumber = part => ["integer", "group", "decimal", "fraction"].includes(part.type);
// parts with every run of number parts put as {0} and other kinds put as asked
function shape(parts, number = isNumber, marks = {}) {
  let text = "";
  let inside = false;
  for (const part of parts) {
    if (number(part)) {
      if (!inside) text += "{0}";
      inside = true;
    } else {
      inside = false;
      text += marks[part.type] ?? part.value;
    }
  }
  return text;
}

function samplesOf(locale) {
  const plural = new Intl.PluralRules(locale);
  return COUNTS.map(count => [count, SAMPLES.find(n => plural.select(n) === count)]).filter(([, n]) => n !== undefined);
}

// one value for every count in order, left empty where it is what "other" has
function forms(samples, make) {
  const other = make(samples.at(-1)[1]);
  return COUNTS.map(count => {
    const sample = samples.find(([found]) => found === count);
    const text = sample && make(sample[1]);
    return count === "other" ? other : !sample || text === other ? "" : text;
  });
}

const unitShape = (locale, unit, unitDisplay) => {
  const format = new Intl.NumberFormat(locale, { style: "unit", unit, unitDisplay });
  return n => shape(format.formatToParts(n));
};

function numbers(locale, rows) {
  const system = new Intl.NumberFormat(locale).resolvedOptions().numberingSystem;
  const systems = system === "latn" ? [system] : [system, "latn"];
  for (const numberingSystem of systems) {
    const suffix = numberingSystem === system ? "" : ":latn";
    const make = options => new Intl.NumberFormat(locale, { numberingSystem, ...options });
    const part = (options, value, type) => make(options).formatToParts(value).find(found => found.type === type)?.value ?? "";
    const range = make({}).formatRangeToParts(3, 5).filter(found => found.type === "literal").map(found => found.value).join("");
    const money = { style: "currency", currency: "USD" };
    rows.set("symbols" + suffix, [
      part({}, 1.5, "decimal"), part({}, 1234567, "group"), part({}, -1, "minusSign"),
      part({ signDisplay: "always" }, 1, "plusSign"), part({ style: "percent" }, 1, "percentSign"),
      part({}, Infinity, "infinity"), part({}, NaN, "nan"), part({ notation: "scientific" }, 1000, "exponentSeparator"),
      make({}).formatRangeToParts(3, 3).find(found => found.type === "approximatelySign")?.value ?? "~", range,
      part(money, 1.5, "decimal"), numberingSystem, part(money, 1234567, "group"),
    ].join(SEPARATOR));
    const groups = make({ useGrouping: "always" }).formatToParts(1234567890).filter(found => found.type === "integer").map(found => found.value.length);
    const from = [1000, 10000, 100000].findIndex(n => make({}).formatToParts(n).some(found => found.type === "group"));
    rows.set("grouping" + suffix, [groups.at(-1), groups.at(-2), from < 0 ? 0 : from + 4].join(SEPARATOR));
    const marks = { minusSign: "-", plusSign: "+", percentSign: "%", currency: "\u00a4" };
    const signs = (options, accounting) => [
      shape(make(options).formatToParts(5), isNumber, marks), shape(make(options).formatToParts(-5), isNumber, marks),
      shape(make({ ...options, signDisplay: "always" }).formatToParts(5), isNumber, marks),
      ...(accounting ? signs({ ...options, currencySign: "accounting" }) : []),
    ];
    rows.set("percent" + suffix, signs({ style: "percent" }).join(SEPARATOR));
    const symbolic = currencyCodes.find(currency => /^\p{S}$/u.test(part({ style: "currency", currency, currencyDisplay: "narrowSymbol" }, 1, "currency")));
    rows.set("currency" + suffix, signs({ style: "currency", currency: symbolic, currencyDisplay: "narrowSymbol" }, true).join(SEPARATOR));
    rows.set("currencycode" + suffix, signs({ style: "currency", currency: "CHF", currencyDisplay: "code" }, true).join(SEPARATOR));
    const short = shape(make({ notation: "compact" }).formatToParts(2e6));
    const amounts = [[symbolic, "narrowSymbol"], ["CHF", "code"]].map(([currency, currencyDisplay]) =>
      shape(make({ style: "currency", currency, currencyDisplay, notation: "compact" }).formatToParts(2e6), isNumber, marks));
    // some regions write money without the space before the short name of the power
    const tight = !amounts[0].includes(short);
    const written = tight ? short.replace(/\s/gu, "") : short;
    if (!amounts.every(text => text.includes(written))) throw new Error(`${locale} compact currency ${amounts} around ${short}`);
    rows.set("currencycompact" + suffix, [...amounts.map(text => text.replace(written, "{0}")), tight ? "tight" : ""].join(SEPARATOR));
  }
}

function compact(locale, rows) {
  const plural = new Intl.PluralRules(locale);
  for (const compactDisplay of ["short", "long"]) {
    const format = new Intl.NumberFormat(locale, { notation: "compact", compactDisplay, maximumFractionDigits: 1, numberingSystem: "latn" });
    for (let power = 3; power < 15; power++) {
      const parts = format.formatToParts(2 * 10 ** power);
      if (!parts.some(part => part.type === "compact")) {
        rows.set(`compact:${compactDisplay}${power}`, "0");
        continue;
      }
      const width = parts.filter(part => part.type === "integer").map(part => part.value).join("").length || 1;
      const found = new Map();
      const start = 10 ** (width - 1);
      const values = [1, 1.1, 1.5, 2, 3, 4, 5, 6, 7, 8, 9].map(n => +(n * start).toFixed(1));
      for (let n = start; n < Math.min(start * 10, start + 32); n++) values.push(n);
      for (const value of values) {
        const text = shape(format.formatToParts(Math.round(value * 10 ** (power - width + 1))));
        const count = plural.select(value);
        if (value === 1) found.set("1", text);
        else if (!found.has(count)) found.set(count, text);
        else if (found.get(count) !== text) throw new Error(`${locale} ${compactDisplay} ${power} ${value}: ${text}`);
      }
      const one = found.get("1") ?? "";
      const other = found.get("other") ?? [...found.values()].at(-1);
      const exact = one && one !== (found.get(plural.select(1)) ?? other) ? one : "";
      rows.set(`compact:${compactDisplay}${power}`,
        [width, exact, ...COUNTS.map(count => count !== "other" && (found.get(count) ?? other) === other ? "" : found.get(count) ?? other)].join(SEPARATOR));
    }
  }
}

function units(locale, rows, samples, compounds) {
  for (const style of STYLES) {
    const shapes = new Map(UNITS.map(unit => [unit, forms(samples, unitShape(locale, unit, style))]));
    for (const [unit, found] of shapes) rows.set(`unit:${style}:${unit}`, found.join(SEPARATOR));
    const full = found => found.map(text => text || found.at(-1));
    const pers = new Map();
    for (const unit of UNITS) {
      const measured = unit === "gram" ? "liter" : "gram";
      const over = full(shapes.get(measured)).at(-1);
      const text = forms(samples, unitShape(locale, `${measured}-per-${unit}`, style)).at(-1);
      if (text.includes(over)) {
        pers.set(unit, text.replace(over, "{0}"));
        rows.set(`per:${style}:${unit}`, pers.get(unit));
      }
    }
    for (const unit of compounds) {
      const [first, second] = unit.split("-per-");
      const text = forms(samples, unitShape(locale, unit, style));
      const composed = pers.has(second) && full(shapes.get(first)).map(found => pers.get(second).replace("{0}", () => found));
      if (!composed || COUNTS.some((count, index) => samples.some(([found]) => found === count) && full(text)[index] !== composed[index]))
        rows.set(`unit:${style}:${unit}`, text.join(SEPARATOR));
    }
  }
}

function relative(locale, rows, samples) {
  for (const style of STYLES) {
    const always = new Intl.RelativeTimeFormat(locale, { style });
    const auto = new Intl.RelativeTimeFormat(locale, { style, numeric: "auto" });
    for (const unit of RELATIVE) {
      const pattern = sign => forms(samples, n => shape(always.formatToParts(sign * n, unit), part => part.unit !== undefined));
      rows.set(`relative:${style}:${unit}`, [...pattern(-1), ...pattern(1)].join(SEPARATOR));
      const phrases = [-2, -1, 0, 1, 2].map(n => {
        const parts = auto.formatToParts(n, unit);
        return parts.some(part => part.unit !== undefined) ? "" : parts.map(part => part.value).join("");
      });
      if (phrases.some(Boolean)) rows.set(`phrases:${style}:${unit}`, phrases.join(SEPARATOR));
    }
  }
}

function lists(locale, rows) {
  for (const type of ["conjunction", "disjunction", "unit"])
    for (const style of STYLES) {
      const format = new Intl.ListFormat(locale, { type, style });
      const joints = count => {
        const items = Array.from({ length: count }, (_, index) => (locale.startsWith("he") ? "\u05d0" : "a") + index);
        const text = format.format(items);
        const found = items.slice(1).map((item, index) => text.slice(text.indexOf(items[index]) + 2, text.indexOf(item)));
        if (!text.startsWith(items[0])) throw new Error(`${locale} list: ${text}`);
        const last = items.at(-1);
        return [found, text.slice(text.lastIndexOf(last) + last.length)];
      };
      const [[pair, afterPair], [more, afterMore]] = [joints(2), joints(4)];
      // a language such as Mongolian closes a list with a word of its own
      const after = afterPair || afterMore ? [afterPair, afterMore] : [];
      rows.set(`list:${type}:${style}`, [...pair, ...more, ...after].join(SEPARATOR));
    }
}

function symbols(locale, rows) {
  for (const currency of currencyCodes) {
    const [symbol, narrow] = ["symbol", "narrowSymbol"].map(currencyDisplay =>
      new Intl.NumberFormat(locale, { style: "currency", currency, currencyDisplay }).formatToParts(1).find(part => part.type === "currency").value);
    if (symbol !== currency || narrow !== currency) rows.set(`symbol:${currency}`, narrow === symbol ? symbol : symbol + SEPARATOR + narrow);
  }
}

function names(locale, rows, samples) {
  const of = (type, options) => new Intl.DisplayNames(locale, { type, fallback: "none", ...options });
  const plain = type => {
    const [long, short, narrow] = STYLES.map(style => of(type, { style, languageDisplay: "standard" }));
    return code => {
      const texts = [long, short, narrow].map(found => found.of(code) ?? "");
      return texts[0] === texts[1] && texts[1] === texts[2] ? texts[0] : texts.join(SEPARATOR);
    };
  };
  const put = (type, codes) => {
    const name = plain(type);
    for (const code of codes) {
      const text = name(code);
      if (text.replaceAll(SEPARATOR, "")) rows.set(`${type}:${code}`, text);
    }
  };
  put("language", languageCodes);
  put("region", regionCodes);
  put("script", scriptCodes);
  put("calendar", calendarCodes);
  put("dateTimeField", FIELDS);
  for (const currency of currencyCodes) {
    const format = new Intl.NumberFormat(locale, { style: "currency", currency, currencyDisplay: "name", maximumFractionDigits: 1, minimumFractionDigits: 0 });
    const said = forms(samples, n => format.formatToParts(n).find(part => part.type === "currency").value);
    const title = of("currency").of(currency) ?? "";
    rows.set(`currency:${currency}`, [title, ...said].join(SEPARATOR));
    if (currency === "CHF") rows.set("currencyname", forms(samples, n => shape(format.formatToParts(n), isNumber, { currency: "\u00a4" })).join(SEPARATOR));
  }
  const standard = of("language", { languageDisplay: "standard" });
  const [region, script] = [of("region").of("DE"), of("script")];
  const french = of("language").of("fr");
  // a locale ICU supports without giving it names, such as pa-Arab
  if (!french || !region) return;
  const one = standard.of("fr-DE").replace(french, "{0}").replace(region, "{1}");
  const [start, end] = one.split("{1}");
  const inside = tag => (standard.of(tag) ?? "").replace(french, "{0}").slice(start.length, end.length ? -end.length : undefined);
  const cyrillic = inside("fr-Cyrl");
  rows.set("details", [one, inside("fr-Cyrl-DE").slice(cyrillic.length, -region.length)].join(SEPARATOR));
  for (const code of scriptCodes) {
    const text = inside(`fr-${code}`);
    if (text && text !== script.of(code) && text !== code) rows.set(`within:${code}`, text);
  }
  for (const code of variantCodes) {
    const text = inside(`fr-${code}`);
    if (text && text !== code.toUpperCase()) rows.set(`variant:${code}`, text);
  }
  const brief = of("language", { languageDisplay: "standard", style: "short" });
  const [dialect, short] = ["long", "short"].map(style => of("language", { style }));
  for (const tag of dialects) {
    const text = dialect.of(tag);
    if (text && (text !== standard.of(tag) || short.of(tag) !== brief.of(tag))) rows.set(`dialect:${tag}`, [text, short.of(tag)].filter((found, index, all) => index === 0 || found !== all[0]).join(SEPARATOR));
  }
}

const rulesFile = async kind => (await (await fetch(`${SUPPLEMENTAL}${kind}.json`)).json()).supplemental;
const RANGE_ENDS = [...Array(121).keys(), 1e6, 2e6, 0.1, 0.5, 1.1, 1.5, 2.1, 3.2, 10.1, 1000000.5];

// the plural of a range for each pair of its ends' plurals, a digit each in the order of the
// forms, other where the first can't be
function ranges(locale) {
  const plural = new Intl.PluralRules(locale);
  const forms = ["zero", "one", "two", "few", "many", "other"];
  const samples = forms.map((form) => RANGE_ENDS.find((value) => plural.select(value) === form));
  return samples.flatMap((start) => samples.map((end) =>
    start === undefined || end === undefined ? 5 : forms.indexOf(plural.selectRange(start, end)))).join("");
}

const cardinals = (await rulesFile("plurals"))["plurals-type-cardinal"];
const ordinals = (await rulesFile("ordinals"))["plurals-type-ordinal"];
const rule = (table, locale) => {
  const found = table[locale] ?? table[locale.split("-")[0]] ?? {};
  return COUNTS.slice(0, 5).map(count => (found[`pluralRule-count-${count}`] ?? "").split("@")[0].trim()).join(SEPARATOR);
};

function measure(locale, compounds) {
  const samples = samplesOf(locale);
  const formats = new Map([["cardinal", rule(cardinals, locale)], ["ordinal", rule(ordinals, locale)], ["ranges", ranges(locale)]]);
  numbers(locale, formats);
  compact(locale, formats);
  units(locale, formats, samples, compounds);
  relative(locale, formats, samples);
  lists(locale, formats);
  symbols(locale, formats);
  const texts = new Map();
  names(locale, texts, samples);
  return [formats, texts];
}

const section = (tags, rows) => `@${tags.join(" ")}\n${[...rows].map(([key, value]) => `${key}\t${value}\n`).join("")}`;
const streams = [];
const index = [];
let position = 0;
for (const language of LANGUAGES) {
  const own = measure(language, UNITS.flatMap(a => UNITS.filter(b => a !== b).map(b => `${a}-per-${b}`)));
  const compounds = [...new Set([...own[0].keys()].filter(key => /^unit:.*-per-/.test(key)).map(key => key.split(":")[2]))];
  const texts = own.map(rows => section([language], rows));
  const regional = [new Map(), new Map()];
  for (const script of SCRIPTS)
    for (const region of ["", ...regionCodes]) {
      const tag = [language, script, region].filter(Boolean).join("-");
      if (tag === language || new Intl.NumberFormat(tag).resolvedOptions().locale !== tag) continue;
      measure(tag, [...new Set([...COMPOUNDS, ...compounds])]).forEach((rows, kind) => {
        const changed = [...rows].filter(([key, value]) => own[kind].get(key) !== value);
        // an empty row takes back one the region lacks
        for (const key of own[kind].keys()) if (!rows.has(key)) changed.push([key, ""]);
        const body = section([], changed);
        if (changed.length) regional[kind].set(body, [...(regional[kind].get(body) ?? []), tag]);
      });
    }
  const row = [language];
  texts.forEach((text, kind) => {
    const whole = text + [...regional[kind]].map(([body, tags]) => `@${tags.join(" ")}${body.slice(1)}`).join("");
    const stream = deflateSync(Buffer.from(whole), { level: 9, memLevel: 9 });
    row.push(position, stream.length);
    position += stream.length;
    streams.push(stream);
    process.stderr.write(`${language} ${Buffer.byteLength(whole)} -> ${stream.length}  `);
  });
  process.stderr.write("\n");
  index.push(row.join(" "));
}
writeFileSync(process.argv[2], Buffer.concat([Buffer.from(`${index.join(";")}\n`), ...streams]));
