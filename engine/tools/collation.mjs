// generates engine/src/script/intl/collation_data.rs
//
//     node engine/tools/collation.mjs <icu source/data/coll directory> <output .rs file>
//
// the root order comes from node's own ICU, the rules of each language from ICU's source

import { readFileSync, writeFileSync } from 'node:fs';
import { join } from 'node:path';

const LANGUAGES = `af ar az be bg bn cs cy da el eo es et fa fi fil fo gu he hi hr hu hy is ka kk
kn ko ky lt lv mk ml mr mt no pa pl ro ru sk sl sq sr sv ta te th tk tr uk ur uz vi zh`.split(/\s+/);
const SCRIPTS = {
  Grek: 'Greek', Cyrl: 'Cyrillic', Geor: 'Georgian', Armn: 'Armenian', Hebr: 'Hebrew',
  Arab: 'Arabic', Deva: 'Devanagari', Beng: 'Bengali', Guru: 'Gurmukhi', Gujr: 'Gujarati',
  Taml: 'Tamil', Telu: 'Telugu', Knda: 'Kannada', Mlym: 'Malayalam', Thai: 'Thai', Hang: 'Hangul',
  Latn: 'Latin', Kana: 'Hiragana}\\p{Script=Katakana',
};
const [source, output] = process.argv.slice(2);

const root = new Intl.Collator('en');
const base = new Intl.Collator('en', { sensitivity: 'base' });
const accent = new Intl.Collator('en', { sensitivity: 'accent' });
const skipped =
  /[^\p{Assigned}]|\p{Co}|\p{Cs}|\p{Unified_Ideograph}|\p{Script=Tangut}|\p{Script=Nushu}/u;

const characters = [];
for (let code = 1; code < 0x1fb00; code++) {
  const character = String.fromCodePoint(code);
  if (skipped.test(character)) continue;
  if (code < 0x10000 || (code >= 0x1f000 && /\p{Emoji}/u.test(character))) characters.push(character);
}
const isMark = text => base.compare(text, '') === 0;
const marks = characters.filter(c => isMark(c) && root.compare(c, '') !== 0 && c.normalize('NFD') === c);

const overlays = [...'\u0334\u0335\u0336\u0337\u0338'];
const letters = {};
for (const script of ['Latin', 'Hebrew', 'Cyrillic', 'Armenian']) {
  const own = new RegExp(`\\p{Script=${script}}`, 'u');
  letters[script] = characters.filter(c =>
    own.test(c) && /\p{Ll}|\p{Lo}/u.test(c) && c.normalize('NFKD') === c &&
    (script !== 'Latin' || c < '{'));
}
const han = [];
for (let code = 0x4e00; code < 0xa000; code++) han.push(String.fromCharCode(code));
const byRoot = [...han].sort(root.compare);
const numbers = Array.from({ length: 90 }, (_, index) => String(index + 10));
const isHan = /\p{Script=Han}/u;
const expansions = [];
function expansion(character) {
  if (isHan.test(character)) {
    let [low, high] = [0, byRoot.length];
    while (low < high) {
      const middle = (low + high) >> 1;
      if (base.compare(byRoot[middle], character) < 0) low = middle + 1;
      else high = middle;
    }
    return base.compare(byRoot[low] ?? '', character) === 0 ? byRoot[low] : undefined;
  }
  if (/\p{No}/u.test(character)) {
    const number = numbers.find(n => base.compare(character, n) === 0);
    if (number) return number;
  }
  for (const own of Object.values(letters)) {
    for (const letter of own) {
      if (base.compare(character, letter) === 0) {
        const overlay = overlays.find(o => accent.compare(character, letter + o) === 0);
        return overlay && letter + overlay;
      }
    }
    if (!own.length || !new RegExp(`\\p{Script_Extensions=${Object.keys(letters).find(k => letters[k] === own)}}`, 'u').test(character)) continue;
    for (const first of own) {
      if (base.compare(character, first) < 0) continue;
      for (const second of own) {
        if (base.compare(character, first + second) === 0) return first + second;
      }
    }
  }
}

const order = [];
for (const character of characters) {
  if (isMark(character)) continue;
  const parts = character.normalize('NFD');
  if (parts !== character) {
    const [first, ...rest] = parts;
    if (rest.every(isMark) && base.compare(character, first) !== 0) order.push(character);
    continue;
  }
  const compatible = character.normalize('NFKD');
  if (compatible !== character && base.compare(character, compatible) === 0) continue;
  const spelled = expansion(character);
  if (spelled) expansions.push([character, spelled]);
  else order.push(character);
}

// \u{1} before a character: differs from the one before it in case or form, \u{2}: in accent,
// \u{3}: not at all
function chain(list) {
  list.sort((a, b) => root.compare(a, b) || (a < b ? -1 : 1));
  let text = '';
  list.forEach((character, index) => {
    const before = list[index - 1];
    if (index && root.compare(before, character) === 0) text += '\x03';
    else if (index && accent.compare(before, character) === 0) text += '\x01';
    else if (index && !isMark(character) && base.compare(before, character) === 0) text += '\x02';
    text += character;
  });
  return text;
}
const controls = order.filter(c => c < '\x04');
if (controls.length) throw new Error('a marker is itself collated');

const quoted = text => '"' + [...text].map(c =>
  c === '"' || c === '\\' ? '\\' + c
    : /\p{L}|\p{N}|[!-~ ]/u.test(c) && !/\p{Bidi_Control}|\p{M}/u.test(c) ? c
      : `\\u{${c.codePointAt(0).toString(16)}}`).join('') + '"';

function scriptRange(name) {
  const own = new RegExp(`[\\p{Script=${name}}]`, 'u');
  const found = order.filter(c => own.test(c) && /\p{L}|\p{M}/u.test(c) && root.compare(c, 'a') >= 0);
  return [found[0], found.at(-1)];
}

function rules(language) {
  const text = readFileSync(join(source, `${language}.txt`), 'utf8').replace(/^\ufeff/, '');
  const name = language === 'zh' ? 'private-pinyin' : 'standard';
  const standard = new RegExp(`\\n {8}${name}\\{(.*?)\\n {8}\\}`, 's').exec(text)?.[1].replace(/Version\{.*?\}/, '');
  if (!standard) return '';
  let rule = [...standard.matchAll(/"([^"]*)"/g)].map(m => m[1]).join('');
  rule = rule.replace(/\\u([0-9A-F]{4})/g, (_, hex) => String.fromCharCode(parseInt(hex, 16)));
  rule = rule.replace(/[\u200e\u200f]/g, '');
  rule = rule.replace(/\[(normalization|optimize|suppressContractions) ?(\[[^\]]*\]|[^[\]])*\]/g, '');
  // the presentation forms and long ligatures of ar stay out
  if (language === 'ar') rule = rule.slice(0, rule.indexOf('&[last'));
  if (language === 'ur') rule = rule.slice(0, rule.indexOf('&[last'));
  return rule;
}

const pinyin = [...han].sort(new Intl.Collator('zh').compare).join('');
const japanese = new Intl.Collator('ja');
const inJapanese = [...han].sort(japanese.compare);
// the characters a Japanese order does not list follow in code point order
let listed = inJapanese.length - 1;
while (listed > 0 && inJapanese[listed - 1] < inJapanese[listed]) listed--;

const zeros = [];
for (let code = 0x30; code < 0x20000; code++) {
  if (/\p{Nd}/u.test(String.fromCodePoint(code))) {
    zeros.push(String.fromCodePoint(code));
    code += 9;
  }
}

const lines = [
  `// the collation order of ICU ${process.versions.icu} (CLDR ${process.versions.cldr}) and what each language changes in it;`,
  '// generated by engine/tools/collation.mjs, regenerate instead of editing',
  '',
  '// \\u{1} before a character: differs from the one before it in case or form, \\u{2}: in',
  '// accent, \\u{3}: not at all',
];
const constant = (name, text) => lines.push(`pub(super) static ${name}: &str = ${quoted(text)};`, '');
constant('ORDER', chain(order));
constant('MARKS', chain(marks));
lines.push('pub(super) static EXPANSIONS: &[(char, &str)] = &[');
for (const [character, text] of expansions) lines.push(`    ('${character}', ${quoted(text)}),`);
lines.push('];', '', '// the first and last letter of each script a language moves ahead of latin');
lines.push('pub(super) static SCRIPTS: &[(&str, char, char)] = &[');
for (const [code, name] of Object.entries(SCRIPTS)) {
  const [first, last] = scriptRange(name);
  const point = c => `'\\u{${c.codePointAt(0).toString(16)}}'`;
  lines.push(`    ("${code}", ${point(first)}, ${point(last)}),`);
}
lines.push('];', '', "// in the syntax of ICU's rules");
lines.push('pub(super) static RULES: &[(&str, &str)] = &[');
for (const language of LANGUAGES) lines.push(`    ("${language}", ${quoted(rules(language))}),`);
lines.push('];', '');
lines.push('// the zero of each run of ten decimal digits');
lines.push('pub(super) static DIGITS: &[char] = &[');
for (const zero of zeros) lines.push(`    '\\u{${zero.codePointAt(0).toString(16)}}',`);
lines.push('];', '');
constant('PINYIN', pinyin);
constant('JAPANESE', inJapanese.slice(0, listed).join(''));
writeFileSync(output, lines.join('\n').trimEnd() + '\n');
console.log(order.length, marks.length, expansions.length, listed, expansions.map(e => e.join('=')).join(' ').slice(0, 900));
