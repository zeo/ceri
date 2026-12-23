// generates engine/src/script/intl/zone_texts.bin, the names of time zones in each language
// locale_texts.bin holds, from the CLDR release the ICU inside node carries
//
//     node engine/tools/zone_texts.mjs <output .bin file>
//
// the file is laid out as locale_texts.bin is, with one stream for each language and one named
// "zones" for what no language changes: "in:<zone>" its metazones, each after the second since
// the epoch it starts at, "gold:<metazone>" its region and reference zone pairs, "of:<zone>" its
// region, with a second field where the region's name stands for the zone.
// a language's rows are "m:<metazone>" and "z:<zone>", the long generic, standard and daylight
// names and then the short ones, "city:<zone>" where the identifier doesn't tell it, "place" the
// pattern a place's time is written with and "partial" the one that adds a place to a name

import { deflateSync } from "node:zlib";
import { readFileSync, writeFileSync } from "node:fs";

const CLDR = `https://raw.githubusercontent.com/unicode-org/cldr-json/${process.versions.cldr.split(".")[0]}.0.0/cldr-json/`;
const SEPARATOR = "\u001f";
const held = readFileSync(new URL("../src/script/intl/locale_texts.bin", import.meta.url));
const LANGUAGES = held.subarray(0, held.indexOf(10)).toString().split(";").map(entry => entry.split(" ")[0]);
const SCRIPTS = ["", "Latn", "Cyrl", "Hans", "Hant"];

async function read(path) {
  for (let attempt = 0; ; attempt += 1) {
    try {
      const response = await fetch(CLDR + path);
      if (!response.ok) throw new Error(`${path}: ${response.status}`);
      return await response.json();
    } catch (error) {
      if (attempt === 3) throw error;
    }
  }
}

const { metazoneInfo, metazones } = (await read("cldr-core/supplemental/metaZones.json")).supplemental.metaZones;
const { primaryZones } = (await read("cldr-core/supplemental/primaryZones.json")).supplemental;
const available = new Set((await read("cldr-core/availableLocales.json")).availableLocales.full);

const resolve = zone => {
  try {
    return new Intl.DateTimeFormat("en", { timeZone: zone }).resolvedOptions().timeZone;
  } catch {
    return undefined;
  }
};
// the zones of a CLDR tree, a zone's own entry over one of an alias
function zonesOf(tree, isZone) {
  const found = new Map();
  (function walk(node, path) {
    if (!isZone(node)) {
      for (const [key, child] of Object.entries(node)) walk(child, path ? `${path}/${key}` : key);
      return;
    }
    const zone = resolve(path);
    if (zone && (zone === path || !found.has(zone))) found.set(zone, node);
  })(tree, "");
  return found;
}

const regionNames = new Intl.DisplayNames("en", { type: "region", fallback: "none" });
const letters = [..."ABCDEFGHIJKLMNOPQRSTUVWXYZ"];
const REGIONS = letters.flatMap(a => letters.map(b => a + b)).filter(code => regionNames.of(code));

const names = node => ["long", "short"].flatMap(width =>
  ["generic", "standard", "daylight"].map(kind => (node[width]?.[kind] ?? "").replace("∅∅∅", "")));

function rowsOf(texts) {
  const rows = new Map([["place", texts.regionFormat], ["partial", texts.fallbackFormat]]);
  for (const [metazone, node] of Object.entries(texts.metazone ?? {})) {
    const fields = names(node);
    if (fields.some(Boolean)) rows.set(`m:${metazone}`, fields.join(SEPARATOR));
  }
  for (const [zone, node] of zonesOf(texts.zone, node => node._type === "zone")) {
    const fields = names(node);
    if (fields.some(Boolean)) rows.set(`z:${zone}`, fields.join(SEPARATOR));
    if (node.exemplarCity && node.exemplarCity !== zone.split("/").at(-1).replaceAll("_", " "))
      rows.set(`city:${zone}`, node.exemplarCity);
  }
  return rows;
}

const files = new Map();
function measure(tag) {
  const { language, script, region } = new Intl.Locale(tag).maximize();
  const asked = [tag, `${language}-${script}-${region}`, `${language}-${script}`];
  if (new Intl.Locale(language).maximize().script === script) asked.push(`${language}-${region}`, language);
  const file = asked.find(name => available.has(name));
  if (!files.has(file))
    files.set(file, read(`cldr-dates-full/main/${file}/timeZoneNames.json`)
      .then(({ main }) => rowsOf(main[file].dates.timeZoneNames)));
  return files.get(file);
}

const section = (tags, rows) => `@${tags.join(" ")}\n${[...rows].map(([key, value]) => `${key}\t${value}\n`).join("")}`;
const streams = [];
const index = [];
let position = 0;
function add(name, text) {
  const stream = deflateSync(Buffer.from(text), { level: 9, memLevel: 9 });
  index.push(`${name} ${position} ${stream.length}`);
  position += stream.length;
  streams.push(stream);
}

for (const language of LANGUAGES) {
  const own = await measure(language);
  const tags = SCRIPTS.flatMap(script => ["", ...REGIONS].map(region => [language, script, region].filter(Boolean).join("-")))
    .filter(tag => tag !== language && new Intl.NumberFormat(tag).resolvedOptions().locale === tag);
  const regional = new Map();
  for (const [at, rows] of (await Promise.all(tags.map(measure))).entries()) {
    const changed = [...rows].filter(([key, value]) => own.get(key) !== value);
    // an empty row takes back one the region lacks
    for (const key of own.keys()) if (!rows.has(key)) changed.push([key, ""]);
    const body = section([], changed);
    if (changed.length) regional.set(body, [...(regional.get(body) ?? []), tags[at]]);
  }
  add(language, section([language], own) + [...regional].map(([body, tags]) => `@${tags.join(" ")}${body.slice(1)}`).join(""));
}

const second = text => Date.parse(`${text.replace(" ", "T")}Z`) / 1000;
const shared = new Map();
for (const [zone, uses] of zonesOf(metazoneInfo.timezone, Array.isArray)) {
  const fields = [];
  let end;
  for (const { usesMetazone: use } of uses) {
    if (end && end !== use._from) fields.push(second(end), "");
    fields.push(use._from ? second(use._from) : 0, use._mzone);
    end = use._to;
  }
  if (end) fields.push(second(end), "");
  shared.set(`in:${zone}`, fields.join(SEPARATOR));
}
// UTC goes by its own name alone
shared.delete("in:UTC");
for (const { mapZone } of metazones) {
  const key = `gold:${mapZone._other}`;
  shared.set(key, [...(shared.has(key) ? [shared.get(key)] : []), mapZone._territory, resolve(mapZone._type)].join(SEPARATOR));
}
for (const region of REGIONS) {
  const locale = new Intl.Locale(`und-${region}`);
  const zones = locale.getTimeZones?.() ?? locale.timeZones ?? [];
  for (const zone of zones) {
    const primary = zones.length === 1 || resolve(primaryZones[region] ?? "") === resolve(zone);
    shared.set(`of:${resolve(zone)}`, primary ? `${region}${SEPARATOR}1` : region);
  }
}
add("zones", section(["zones"], shared));
writeFileSync(process.argv[2], Buffer.concat([Buffer.from(`${index.join(";")}\n`), ...streams]));
