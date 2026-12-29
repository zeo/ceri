use ceri_engine::{APP_ORIGIN, AppUrl, Document, ResourceBundle, ScriptRuntime};
use std::cell::RefCell;
use std::rc::Rc;

fn run(source: &str) -> Result<String, String> {
    let document = Document::parse("<p id='status'></p>").expect("document");
    let mut runtime = ScriptRuntime::new(Rc::new(RefCell::new(document)));
    runtime
        .execute(source)
        .map_err(|error| error.message.clone())?;
    runtime
        .advance_time(1000)
        .map_err(|error| error.message.clone())?;
    Ok(runtime.logs().join("\n"))
}

fn check(cases: &[(&str, &str, &str)]) {
    let mut failures = Vec::new();
    for (name, source, expected) in cases {
        match std::panic::catch_unwind(|| run(source)) {
            Ok(Ok(output)) if output == *expected => {}
            Ok(Ok(output)) => {
                failures.push(format!("{name}: expected {expected:?}, got {output:?}"))
            }
            Ok(Err(error)) => failures.push(format!("{name}: failed with {error}")),
            Err(_) => failures.push(format!("{name}: panicked")),
        }
    }
    assert!(failures.is_empty(), "\n{}", failures.join("\n"));
}

#[test]
fn strings_built_by_appending_keep_every_alias_apart() {
    check(&[
        (
            "a loop of appends",
            "let s = ''; for (let i = 0; i < 20000; i++) s += 'ab' + (i % 7); console.log(s.length, s.slice(-6), s.charCodeAt(5))",
            "60000 ab6ab0 49",
        ),
        (
            "copies taken along the way",
            "let s = 'x'.repeat(100); const keep = []; for (let i = 0; i < 300; i++) { if (i % 50 == 0) keep.push(s); s += 'y'; } console.log(keep.map((k) => k.length).join(','), s.length, keep[0].endsWith('xx'), keep[1].endsWith('xy'))",
            "100,150,200,250,300,350 400 true false",
        ),
        (
            "two names for one string",
            "let s = 'ab'.repeat(40); let t = s; s = s + 'c'; t = t + 'd'; console.log(s.slice(-2), t.slice(-2), s.length, t.length)",
            "bc bd 81 81",
        ),
        (
            "a hot function",
            "function build(n) { let s = ''; for (let i = 0; i < n; i++) { s = s + String.fromCharCode(97 + i % 26); } return s } let all = ''; for (let r = 0; r < 50; r++) all = build(1000); console.log(all.length, all.slice(0, 3), all.slice(-3))",
            "1000 abc jkl",
        ),
        (
            "wide characters",
            "let s = 'é'; for (let i = 0; i < 100; i++) s += 'ü'; console.log(s.length, s.charCodeAt(100), s.codePointAt(0))",
            "101 252 233",
        ),
        (
            "a string added to itself",
            "let s = 'ab'.repeat(40); s += s; s = s + s; console.log(s.length, s.slice(78, 82))",
            "320 abab",
        ),
        (
            "a symbol on the right throws and leaves the string",
            "(() => { let s = 'x'.repeat(40); try { s = s + Symbol() } catch {} let t = 'x'.repeat(40); for (let i = 0; i < 3000; i++) { try { t = t + Symbol() } catch {} } console.log(typeof s + s.length, typeof t + t.length) })()",
            "string40 string40",
        ),
        (
            "a throwing toString on the right leaves the string",
            "(() => { let s = 'x'.repeat(40); for (let i = 0; i < 3000; i++) { try { s = s + { toString() { throw 1 } } } catch {} } console.log(typeof s + s.length) })()",
            "string40",
        ),
        (
            "a toString on the right reads the string being appended to",
            "(() => { let s = 'x'.repeat(40); s = s + { toString() { return s.length } }; let t = 'y'.repeat(40); for (let i = 0; i < 3000; i++) t = t.slice(0, 40) + { toString() { return t.length } }; console.log(s.slice(38), t.slice(38)) })()",
            "xx40 yy42",
        ),
    ]);
}

#[test]
fn operators_follow_the_specification() {
    check(&[
        (
            "remainder",
            "console.log(7 % 3, -7 % 3, 5.5 % 2)",
            "1 -1 1.5",
        ),
        (
            "exponent",
            "console.log(2 ** 10, (-2) ** 3, 2 ** -1, 1 ** NaN)",
            "1024 -8 0.5 NaN",
        ),
        (
            "bitwise",
            "console.log(5 & 3, 5 | 3, 5 ^ 3, ~5, 1 << 31, -16 >> 2, -16 >>> 28)",
            "1 7 6 -6 -2147483648 -4 15",
        ),
        (
            "bitwise on sums past 32 bits in a hot loop",
            "(() => { let h = 0; for (let i = 0; i < 20000; i++) h = (h * 31 + i) | 0; let f = 2166136261; for (let i = 0; i < 20000; i++) { f ^= i & 255; f = (f * 16777619) >>> 0; } const big = [2 ** 31, 2 ** 32 + 5, -(2 ** 31) - 1, 2 ** 53, 2 ** 63, NaN, 1e300, -1.5, 4294967295.7, 2 ** 62 + 2 ** 40]; const out = []; for (let n = 0; n < 40; n++) for (const v of big) if (n == 39) out.push(v | 0, v >>> 0, v ^ 1); console.log(h, f, out.join()) })()",
            "-1237055728 2705876372 -2147483648,2147483648,-2147483647,5,5,4,2147483647,2147483647,2147483646,0,0,1,0,0,1,0,0,1,0,0,1,-1,4294967295,-2,-1,4294967295,-2,0,0,1",
        ),
        (
            "increment",
            "let a = 1; const b = a++; const c = ++a; console.log(a, b, c)",
            "3 1 3",
        ),
        (
            "compound",
            "let x = 10; x += 5; x -= 3; x *= 2; x /= 4; x %= 4; x **= 3; console.log(x)",
            "8",
        ),
        (
            "logical assignment",
            "let a = null; a ??= 1; let b = 0; b ||= 2; let c = 3; c &&= 4; console.log(a, b, c)",
            "1 2 4",
        ),
        (
            "nullish",
            "console.log(null ?? 'd', 0 ?? 'd', undefined ?? false, '' || 'or')",
            "d 0 false or",
        ),
        (
            "optional chain",
            "const o = { a: { b: () => 'hi' } }; console.log(o?.a?.b(), o.x?.y.z, o.x?.(), o.a?.['b']?.())",
            "hi undefined undefined hi",
        ),
        ("comma", "let i = (1, 2, 3); console.log(i)", "3"),
        (
            "typeof",
            "console.log(typeof 1, typeof 'a', typeof null, typeof undefined, typeof {}, typeof (() => 1), typeof Symbol(), typeof undeclared)",
            "number string object undefined object function symbol undefined",
        ),
        (
            "void and delete",
            "const o = { a: 1, b: 2 }; console.log(void 0, delete o.a, 'a' in o, 'b' in o)",
            "undefined true false true",
        ),
        (
            "loose equality",
            "console.log(1 == '1', 0 == '', null == undefined, null == 0, NaN == NaN, [1] == 1, '1,2' == [1, 2])",
            "true true true false false true true",
        ),
        (
            "strict equality",
            "console.log(1 === 1.0, '1' === 1, NaN === NaN, 0 === -0)",
            "true false false true",
        ),
        (
            "string comparison",
            "console.log('a' < 'b', 'B' < 'a', '10' < '9', 10 < 9, '10' < 9)",
            "true true true false false",
        ),
        (
            "addition coercion",
            "console.log(1 + '2', '3' * '4', true + 1, [] + {}, null + 1, undefined + 1, [1, 2] + [3])",
            "12 12 2 [object Object] 1 NaN 1,23",
        ),
        (
            "number formatting",
            "console.log(0.1 + 0.2, 1e21, 123456789012345680000, 1 / 3, -0, 2 ** 53, 5e-7)",
            "0.30000000000000004 1e+21 123456789012345680000 0.3333333333333333 -0 9007199254740992 5e-7",
        ),
        (
            "number parsing",
            "console.log(+'  42 ', +'0x1f', +'1e3', +'', +'abc', +[], +[7], +null, +true)",
            "42 31 1000 0 NaN 0 7 0 1",
        ),
        (
            "conditional",
            "console.log(1 ? 'a' : 'b', 0 ? 'a' : '' ? 'b' : 'c')",
            "a c",
        ),
        (
            "instanceof",
            "class A {} class B extends A {} const b = new B(); console.log(b instanceof B, b instanceof A, b instanceof Object, [] instanceof Array, {} instanceof Array)",
            "true true true true false",
        ),
        (
            "valueOf and toString",
            "const money = { valueOf() { return 5; }, toString() { return 'five'; } }; console.log(money + 1, `${money}`, money * 2, String(money))",
            "6 five 10 five",
        ),
        (
            "in with arrays",
            "console.log(0 in [1], 1 in [1], 'length' in [])",
            "true false true",
        ),
    ]);
}

#[test]
fn statements_and_control_flow_work() {
    check(&[
        (
            "for loop",
            "let s = ''; for (let i = 0; i < 5; i++) { if (i === 1) continue; if (i === 4) break; s += i; } console.log(s)",
            "023",
        ),
        (
            "while and do",
            "let n = 0; while (n < 3) n++; let m = 10; do { m++; } while (m < 5); console.log(n, m)",
            "3 11",
        ),
        (
            "labels",
            "let out = []; outer: for (let i = 0; i < 3; i++) { for (let j = 0; j < 3; j++) { if (j === 1) continue outer; if (i === 2) break outer; out.push(i + '' + j); } } console.log(out.join())",
            "00,10",
        ),
        (
            "labeled block",
            "block: { console.log('in'); break block; console.log('never'); } console.log('out')",
            "in\nout",
        ),
        (
            "switch",
            "function f(x) { switch (x) { case 1: return 'one'; case 2: case 3: return 'few'; default: return 'many'; } } console.log(f(1), f(3), f(9))",
            "one few many",
        ),
        (
            "switch fallthrough",
            "let s = ''; switch (2) { case 1: s += 'a'; case 2: s += 'b'; case 3: s += 'c'; break; case 4: s += 'd'; } console.log(s)",
            "bc",
        ),
        (
            "for in",
            "const o = { b: 1, a: 2, 1: 'x', 0: 'y' }; const keys = []; for (const k in o) keys.push(k); console.log(keys.join())",
            "0,1,b,a",
        ),
        (
            "for in inherited",
            "const base = { inherited: 1 }; const o = Object.create(base); o.own = 2; const keys = []; for (const k in o) keys.push(k); console.log(keys.join())",
            "own,inherited",
        ),
        (
            "for of",
            "let total = 0; for (const n of [1, 2, 3]) total += n; for (const c of 'ab') total += c; console.log(total)",
            "6ab",
        ),
        (
            "closures per iteration",
            "const fs = []; for (let i = 0; i < 3; i++) fs.push(() => i); console.log(fs.map((f) => f()).join())",
            "0,1,2",
        ),
        (
            "var hoisting",
            "function f() { console.log(v); var v = 1; return v; } console.log(f())",
            "undefined\n1",
        ),
        (
            "function hoisting",
            "console.log(hoisted()); function hoisted() { return 'up'; }",
            "up",
        ),
        (
            "try finally",
            "function f() { try { return 'try'; } finally { console.log('finally'); } } console.log(f())",
            "finally\ntry",
        ),
        (
            "finally overrides",
            "function f() { try { throw new Error('x'); } catch (e) { return 'catch'; } finally { return 'finally'; } } console.log(f())",
            "finally",
        ),
        (
            "catch without binding",
            "try { null.x; } catch { console.log('caught'); }",
            "caught",
        ),
        (
            "break through finally",
            "let log = []; for (const i of [1, 2]) { try { if (i === 1) continue; break; } finally { log.push('f' + i); } } console.log(log.join())",
            "f1,f2",
        ),
        (
            "nested rethrow",
            "try { try { throw 1; } finally { console.log('inner'); } } catch (e) { console.log('outer', e); }",
            "inner\nouter 1",
        ),
        (
            "throw any value",
            "try { throw { code: 7 }; } catch (e) { console.log(e.code); }",
            "7",
        ),
        (
            "TDZ",
            "try { x; let x = 1; } catch (e) { console.log(e instanceof ReferenceError); }",
            "true",
        ),
        (
            "const assignment",
            "const c = 1; try { c = 2; } catch (e) { console.log(e.name); }",
            "TypeError",
        ),
        (
            "block scoping",
            "let a = 1; { let a = 2; console.log(a); } console.log(a)",
            "2\n1",
        ),
    ]);
}

#[test]
fn functions_and_destructuring_work() {
    check(&[
        (
            "defaults",
            "function f(a, b = a * 2, ...rest) { return [a, b, rest.length].join(); } console.log(f(1), f(1, 5, 6, 7), f.length)",
            "1,2,0 1,5,2 1",
        ),
        (
            "arguments",
            "function f() { return arguments.length + ':' + arguments[1]; } console.log(f('a', 'b', 'c'))",
            "3:b",
        ),
        (
            "spread calls",
            "function sum(a, b, c) { return a + b + c; } const args = [1, 2]; console.log(sum(...args, 3), sum(...[1, 2, 3]))",
            "6 6",
        ),
        (
            "object destructuring",
            "const { a, b: { c = 3 } = {}, ...rest } = { a: 1, d: 4, e: 5 }; console.log(a, c, Object.keys(rest).join())",
            "1 3 d,e",
        ),
        (
            "array destructuring",
            "const [x, , y = 9, ...z] = [1, 2, undefined, 4, 5]; console.log(x, y, z.join())",
            "1 9 4,5",
        ),
        (
            "swap",
            "let a = 1, b = 2; [a, b] = [b, a]; console.log(a, b)",
            "2 1",
        ),
        (
            "parameter patterns",
            "function f({ name, tags: [first] = [] }) { return name + first; } console.log(f({ name: 'n', tags: ['t'] }))",
            "nt",
        ),
        (
            "arrow this",
            "const o = { name: 'o', run() { return [1].map(() => this.name)[0]; } }; console.log(o.run())",
            "o",
        ),
        (
            "method this",
            "const o = { v: 3, get() { return this.v; } }; const g = o.get; console.log(o.get(), (0, o.get).call({ v: 4 }))",
            "3 4",
        ),
        (
            "call apply bind",
            "function f(a, b) { return this.x + a + b; } const t = { x: 1 }; console.log(f.call(t, 2, 3), f.apply(t, [4, 5]), f.bind(t, 10)(20), f.bind(t).name)",
            "6 10 31 bound f",
        ),
        (
            "recursion",
            "function fib(n) { return n < 2 ? n : fib(n - 1) + fib(n - 2); } console.log(fib(20))",
            "6765",
        ),
        (
            "deep recursion",
            "function depth(n) { return n === 0 ? 0 : 1 + depth(n - 1); } console.log(depth(5000))",
            "5000",
        ),
        (
            "named function expression",
            "const f = function fact(n) { return n <= 1 ? 1 : n * fact(n - 1); }; console.log(f(5), f.name)",
            "120 fact",
        ),
        (
            "inferred names",
            "const a = () => 1; const o = { m() {}, k: function () {} }; console.log(a.name, o.m.name, o.k.name)",
            "a m k",
        ),
        (
            "function constructor",
            "const add = new Function('a', 'b', 'return a + b'); console.log(add(2, 3), add.length)",
            "5 2",
        ),
        (
            "tagged template",
            "function tag(strings, ...values) { return strings.raw.join('|') + values.join(','); } console.log(tag`a${1}b${2}\\n`)",
            "a|b|\\n1,2",
        ),
        (
            "template literal",
            "const n = 3; console.log(`n=${n + 1} ${[1, 2]}`)",
            "n=4 1,2",
        ),
        (
            "getters in literals",
            "const o = { _v: 1, get v() { return this._v * 10; }, set v(x) { this._v = x; } }; o.v = 5; console.log(o.v)",
            "50",
        ),
        (
            "computed and shorthand",
            "const k = 'key', v = 1; const o = { [k + 2]: v, v, 'quoted': 2, 3: 'n' }; console.log(o.key2, o.v, o.quoted, o[3])",
            "1 1 2 n",
        ),
        (
            "proto in literal",
            "const base = { hi() { return 'hi'; } }; const o = { __proto__: base }; console.log(o.hi(), Object.getPrototypeOf(o) === base)",
            "hi true",
        ),
        (
            "spread objects",
            "const a = { x: 1, y: 2 }; const b = { ...a, y: 3, ...null }; console.log(JSON.stringify(b))",
            "{\"x\":1,\"y\":3}",
        ),
    ]);
}

#[test]
fn classes_follow_the_specification() {
    check(&[
        (
            "methods and statics",
            "class P { constructor(x) { this.x = x; } double() { return this.x * 2; } static of(x) { return new P(x); } } console.log(P.of(4).double(), typeof P)",
            "8 function",
        ),
        (
            "inheritance and super",
            "class A { constructor(n) { this.n = n; } hi() { return 'A' + this.n; } } class B extends A { constructor() { super(2); } hi() { return super.hi() + 'B'; } } console.log(new B().hi())",
            "A2B",
        ),
        (
            "fields",
            "class C { a = 1; b = this.a + 1; static s = 'static'; } const c = new C(); console.log(c.a, c.b, C.s)",
            "1 2 static",
        ),
        (
            "private members",
            "class Counter { #count = 0; #step() { this.#count++; } get value() { return this.#count; } tick() { this.#step(); return this; } static has(o) { return #count in o; } } const c = new Counter(); c.tick().tick(); console.log(c.value, Counter.has(c), Counter.has({}))",
            "2 true false",
        ),
        (
            "private brand check",
            "class A { #x = 1; static read(o) { return o.#x; } } try { A.read({}); } catch (e) { console.log(e instanceof TypeError); }",
            "true",
        ),
        (
            "static blocks",
            "class C { static v; static { C.v = 'ready'; } } console.log(C.v)",
            "ready",
        ),
        (
            "accessors",
            "class T { #t = 0; get temp() { return this.#t; } set temp(v) { this.#t = v * 2; } } const t = new T(); t.temp = 5; console.log(t.temp)",
            "10",
        ),
        (
            "new.target",
            "class A { constructor() { this.kind = new.target.name; } } class B extends A {} console.log(new A().kind, new B().kind)",
            "A B",
        ),
        (
            "extends Error",
            "class AppError extends Error { constructor(m) { super(m); this.name = 'AppError'; } } try { throw new AppError('bad'); } catch (e) { console.log(e instanceof AppError, e instanceof Error, e.message, String(e)); }",
            "true true bad AppError: bad",
        ),
        (
            "extends null prototype",
            "class A {} console.log(Object.getPrototypeOf(A.prototype) === Object.prototype)",
            "true",
        ),
        (
            "class without new",
            "class A {} try { A(); } catch (e) { console.log(e instanceof TypeError); }",
            "true",
        ),
        (
            "super before this",
            "class A {} class B extends A { constructor() { this.x = 1; super(); } } try { new B(); } catch (e) { console.log(e instanceof ReferenceError); }",
            "true",
        ),
        (
            "derived default constructor",
            "class A { constructor(a, b) { this.sum = a + b; } } class B extends A {} console.log(new B(2, 3).sum)",
            "5",
        ),
        (
            "function constructors",
            "function Point(x) { this.x = x; } Point.prototype.get = function () { return this.x; }; const p = new Point(7); console.log(p.get(), p.constructor === Point)",
            "7 true",
        ),
        (
            "class expression",
            "const K = class Named { who() { return Named.name; } }; console.log(new K().who())",
            "Named",
        ),
        (
            "symbol methods",
            "class Bag { *[Symbol.iterator]() { yield 1; yield 2; } } console.log([...new Bag()].join())",
            "1,2",
        ),
        (
            "toString override",
            "class V { toString() { return 'V!'; } } console.log(`${new V()}`, new V() + '')",
            "V! V!",
        ),
    ]);
}

#[test]
fn at_prefixed_strings_and_symbols_are_distinct_property_keys() {
    check(&[
        (
            "ordinary strings survive enumeration and JSON",
            r#"
                const o = { "@@ui_locale": "en", "@@iterator": 7, "@@": 3, [Symbol.iterator]: 9 };
                console.log(Object.keys(o).join(), Reflect.ownKeys(o).length);
                const symbols = Object.getOwnPropertySymbols(o);
                console.log(symbols.length, symbols[0] === Symbol.iterator, o[symbols[0]]);
                console.log(JSON.stringify(o));
            "#,
            "@@ui_locale,@@iterator,@@ 4\n1 true 9\n{\"@@ui_locale\":\"en\",\"@@iterator\":7,\"@@\":3}",
        ),
        (
            "string keys do not replace well-known symbols",
            r#"
                const a = [1, 2];
                a["@@iterator"] = null;
                a["@@toStringTag"] = "Pretend";
                console.log([...a].join(), Object.prototype.toString.call(a));
                const s = Symbol.iterator;
                console.log(String(s), s.description, Symbol.keyFor(s), s === Symbol.for("Symbol.iterator"));
            "#,
            "1,2 [object Array]\nSymbol(Symbol.iterator) Symbol.iterator undefined false",
        ),
    ]);
}

#[test]
fn objects_and_builtins_behave_like_the_spec() {
    check(&[
        (
            "property order",
            "const o = { b: 1, 2: 'two', a: 2, 1: 'one' }; console.log(Object.keys(o).join())",
            "1,2,b,a",
        ),
        (
            "defineProperty",
            "const o = {}; Object.defineProperty(o, 'x', { value: 1 }); o.x = 2; console.log(o.x, Object.keys(o).length, JSON.stringify(Object.getOwnPropertyDescriptor(o, 'x')))",
            "1 0 {\"value\":1,\"writable\":false,\"enumerable\":false,\"configurable\":false}",
        ),
        (
            "strict read-only write",
            "'use strict'; const o = Object.freeze({ a: 1 }); try { o.a = 2; } catch (e) { console.log(e instanceof TypeError, Object.isFrozen(o)); }",
            "true true",
        ),
        (
            "accessor descriptors",
            "const o = {}; let hits = 0; Object.defineProperty(o, 'v', { get() { hits++; return 42; }, enumerable: true }); console.log(o.v, o.v, hits, Object.keys(o).join())",
            "42 42 2 v",
        ),
        (
            "prototype chain",
            "const a = { greet() { return 'hi ' + this.name; } }; const b = Object.create(a, { name: { value: 'b', enumerable: true } }); console.log(b.greet(), a.isPrototypeOf(b), b.hasOwnProperty('greet'))",
            "hi b true false",
        ),
        (
            "setPrototypeOf",
            "const a = { x: 1 }; const b = {}; Object.setPrototypeOf(b, a); console.log(b.x, Object.getPrototypeOf(b) === a)",
            "1 true",
        ),
        (
            "null prototype",
            "const o = Object.create(null); o.k = 1; console.log(typeof o.toString, Object.keys(o).join())",
            "undefined k",
        ),
        (
            "toString tags",
            "console.log(Object.prototype.toString.call([]), Object.prototype.toString.call(null), Object.prototype.toString.call(() => 1), String({}))",
            "[object Array] [object Null] [object Function] [object Object]",
        ),
        (
            "symbols",
            "const s = Symbol('tag'); const o = { [s]: 1, plain: 2 }; console.log(s.toString(), s.description, Object.keys(o).join(), o[s], Object.getOwnPropertySymbols(o).length)",
            "Symbol(tag) tag plain 1 1",
        ),
        (
            "symbol registry",
            "console.log(Symbol.for('app') === Symbol.for('app'), Symbol('a') === Symbol('a'), Symbol.keyFor(Symbol.for('app')))",
            "true false app",
        ),
        (
            "wrappers",
            "console.log(typeof new Number(5), new Number(5) + 1, new String('ab').length, Boolean(''), String(123), Number('12'))",
            "object 6 2 false 123 12",
        ),
        (
            "number methods",
            "console.log((255).toString(16), (0.5).toString(2), Number.isInteger(5), Number.isNaN('x'), Number.MAX_SAFE_INTEGER)",
            "ff 0.1 true false 9007199254740991",
        ),
        (
            "errors",
            "const e = new RangeError('out'); console.log(e.name, e.message, e instanceof Error, String(e), Object.prototype.toString.call(e))",
            "RangeError out true RangeError: out [object Error]",
        ),
        (
            "error cause",
            "const e = new Error('top', { cause: 'root' }); console.log(e.cause)",
            "root",
        ),
        (
            "array constructor",
            "console.log(Array(3).length, Array(1, 2).join(), Array.of(7).join(), Array.from('abc').join('-'), Array.from({ length: 2 }, (_, i) => i * 2).join())",
            "3 1,2 7 a-b-c 0,2",
        ),
        (
            "array iterators",
            "const it = ['a', 'b'].entries(); console.log([...it].map((e) => e.join(':')).join())",
            "0:a,1:b",
        ),
        (
            "JSON parse",
            "const v = JSON.parse('{\"b\":[1,{\"c\":null}],\"a\":\"\\\\u0041\"}'); console.log(Object.keys(v).join(), v.b[1].c, v.a)",
            "b,a null A",
        ),
        (
            "JSON syntax error",
            "try { JSON.parse('{bad'); } catch (e) { console.log(e.name); }",
            "SyntaxError",
        ),
        (
            "globalThis",
            "var g = 1; console.log(globalThis.g, window.g, typeof globalThis.Object)",
            "1 1 function",
        ),
        (
            "hasOwn",
            "console.log(Object.hasOwn({ a: 1 }, 'a'), Object.hasOwn({}, 'toString'))",
            "true false",
        ),
        (
            "fromEntries",
            "console.log(JSON.stringify(Object.fromEntries([['a', 1], ['b', 2]])))",
            "{\"a\":1,\"b\":2}",
        ),
        (
            "Object.is",
            "console.log(Object.is(NaN, NaN), Object.is(0, -0), Object.is('a', 'a'))",
            "true false true",
        ),
        (
            "unknown host property",
            "console.log(document.notAProperty, typeof window.alsoMissing)",
            "undefined undefined",
        ),
    ]);
}

#[test]
fn generators_iterate_lazily() {
    check(&[
        (
            "basic",
            "function* g() { yield 1; yield 2; return 3; } const it = g(); console.log(JSON.stringify([it.next(), it.next(), it.next(), it.next()]))",
            "[{\"value\":1,\"done\":false},{\"value\":2,\"done\":false},{\"value\":3,\"done\":true},{\"done\":true}]",
        ),
        (
            "send values",
            "function* g() { const a = yield 'first'; const b = yield a * 2; return a + b; } const it = g(); it.next(); console.log(it.next(5).value, it.next(7).value)",
            "10 12",
        ),
        (
            "infinite",
            "function* naturals() { let n = 0; while (true) yield n++; } const out = []; for (const n of naturals()) { if (n > 4) break; out.push(n); } console.log(out.join())",
            "0,1,2,3,4",
        ),
        (
            "delegation",
            "function* inner() { yield 'a'; yield 'b'; return 'r'; } function* outer() { const r = yield* inner(); yield r; yield* [1, 2]; } console.log([...outer()].join())",
            "a,b,r,1,2",
        ),
        (
            "return closes",
            "let closed = false; function* g() { try { yield 1; yield 2; } finally { closed = true; } } for (const v of g()) { break; } console.log(closed)",
            "true",
        ),
        (
            "throw into",
            "function* g() { try { yield 1; } catch (e) { yield 'caught ' + e; } } const it = g(); it.next(); console.log(it.throw('boom').value)",
            "caught boom",
        ),
        (
            "early return",
            "function* g() { yield 1; yield 2; } const it = g(); it.next(); console.log(JSON.stringify(it.return('done')), JSON.stringify(it.next()))",
            "{\"value\":\"done\",\"done\":true} {\"done\":true}",
        ),
        (
            "custom iterable",
            "const range = { from: 1, to: 3, [Symbol.iterator]() { let c = this.from, t = this.to; return { next: () => c <= t ? { value: c++, done: false } : { value: undefined, done: true } }; } }; console.log([...range].join(), Array.from(range).length)",
            "1,2,3 3",
        ),
        (
            "destructuring a generator",
            "function* g() { yield 'x'; yield 'y'; yield 'z'; } const [first, ...others] = g(); console.log(first, others.join())",
            "x y,z",
        ),
        (
            "generator methods",
            "class Tree { constructor(v) { this.v = v; } *[Symbol.iterator]() { yield this.v; } } const o = { *items() { yield* new Tree(9); } }; console.log([...o.items()].join())",
            "9",
        ),
    ]);
}

#[test]
fn async_functions_suspend_on_pending_promises() {
    check(&[
        (
            "half a million awaits in one drain",
            "(async () => { const step = async (n) => n + 1; let n = 0; for (let i = 0; i < 600000; i++) n = await step(n); console.log(n) })()",
            "600000",
        ),
        (
            "ordering",
            "async function f() { console.log('start'); await null; console.log('after'); } f(); console.log('sync')",
            "start\nsync\nafter",
        ),
        (
            "await values",
            "async function f() { const a = await 1; const b = await Promise.resolve(2); return a + b; } f().then((v) => console.log(v))",
            "3",
        ),
        (
            "pending resolution",
            "let resolve; const p = new Promise((r) => { resolve = r; }); async function wait() { const v = await p; console.log('got', v); } wait(); console.log('waiting'); resolve('it')",
            "waiting\ngot it",
        ),
        (
            "rejection",
            "async function f() { throw new TypeError('nope'); } f().catch((e) => console.log(e.name, e.message))",
            "TypeError nope",
        ),
        (
            "try around await",
            "async function f() { try { await Promise.reject(new Error('r')); } catch (e) { return 'handled ' + e.message; } } f().then(console.log)",
            "handled r",
        ),
        (
            "thenable",
            "const thenable = { then(resolve) { resolve('thenable value'); } }; (async () => console.log(await thenable))()",
            "thenable value",
        ),
        (
            "async arrow",
            "const f = async (x) => x * 2; f(21).then((v) => console.log(v))",
            "42",
        ),
        (
            "async methods",
            "class Api { async load() { await 0; return 'loaded'; } } new Api().load().then(console.log)",
            "loaded",
        ),
        (
            "sequential awaits",
            "async function f() { const out = []; for (const n of [1, 2, 3]) { out.push(await n); } return out.join(); } f().then(console.log)",
            "1,2,3",
        ),
        (
            "promise chain",
            "Promise.resolve(1).then((v) => v + 1).then((v) => { throw v; }).catch((v) => console.log('caught', v))",
            "caught 2",
        ),
        (
            "returning promise",
            "async function inner() { return 'inner'; } async function outer() { return inner(); } outer().then(console.log)",
            "inner",
        ),
        (
            "finally with await",
            "async function f() { try { await null; return 'body'; } finally { console.log('cleanup'); } } f().then(console.log)",
            "cleanup\nbody",
        ),
    ]);
}

#[test]
fn async_generators_and_for_await_work() {
    check(&[
        (
            "for await",
            "async function* g() { yield 1; await null; yield 2; } (async () => { const out = []; for await (const v of g()) out.push(v); console.log(out.join()); })()",
            "1,2",
        ),
        (
            "for await over promises",
            "(async () => { let s = 0; for await (const v of [Promise.resolve(1), 2, Promise.resolve(3)]) s += v; console.log(s); })()",
            "6",
        ),
        (
            "next queue",
            "async function* g() { yield 'a'; yield 'b'; } const it = g(); it.next().then((r) => console.log(r.value)); it.next().then((r) => console.log(r.value)); it.next().then((r) => console.log(r.done))",
            "a\nb\ntrue",
        ),
        (
            "yield awaits",
            "async function* g() { yield Promise.resolve('resolved'); } g().next().then((r) => console.log(r.value))",
            "resolved",
        ),
        (
            "async delegation",
            "async function* inner() { yield 1; yield 2; } async function* outer() { yield* inner(); yield 3; } (async () => { const out = []; for await (const v of outer()) out.push(v); console.log(out.join()); })()",
            "1,2,3",
        ),
        (
            "async iterator protocol",
            "const source = { [Symbol.asyncIterator]() { let i = 0; return { next: async () => ({ value: i, done: i++ >= 2 }) }; } }; (async () => { const out = []; for await (const v of source) out.push(v); console.log(out.join()); })()",
            "0,1",
        ),
    ]);
}

#[test]
fn errors_surface_with_spec_types() {
    check(&[
        (
            "reference",
            "try { missing; } catch (e) { console.log(e.name, e.message); }",
            "ReferenceError missing is not defined",
        ),
        (
            "null property",
            "try { null.x; } catch (e) { console.log(e.name); }",
            "TypeError",
        ),
        (
            "not a function",
            "try { (1)(); } catch (e) { console.log(e.name); }",
            "TypeError",
        ),
        (
            "not iterable",
            "try { const [a] = 1; } catch (e) { console.log(e.name); }",
            "TypeError",
        ),
        (
            "not iterable names the source as v8 does",
            "var o = { list: null, f() {} }, e = null, a, said = [];
            for (const run of [() => [...e], () => { for (const x of o.f()); }, () => { const [a] = e; },
                () => { const [a] = o.f; }, () => { [a] = e; }, () => [...[1].q], () => [...(0, !e)],
                () => [...(o.list ?? -1)], () => [...o?.list], () => [...e ? e : e], () => Math.max(...o.list),
                () => Math.max(...1), () => new Set(1), () => [...{}], () => [...o['list']], () => [...o[e]],
                () => [...~1], () => [...!0], () => [...1 + 2], () => [...o['li' + 'st']], () => { const [a] = -1; },
                () => { const [a] = 's'.length; }, () => { const [[a]] = [1]; }, () => [...(e, e, 1)], () => [...{ a: 1, b: e }]]) {
                try { run(); } catch (error) { said.push(error.message); }
            }
            console.log(said.join('|'));",
            "e is not iterable|o.f is not a function or its return value is not iterable|e is not iterable|function is not iterable (cannot read property Symbol(Symbol.iterator))|object null is not iterable (cannot read property Symbol(Symbol.iterator))|[1].q is not iterable|(0 , (!e)) is not iterable|(o.list ?? -1) is not iterable|(intermediate value) is not iterable|(intermediate value)(intermediate value)(intermediate value) is not iterable|o.list is not iterable (cannot read property null)|Spread syntax requires ...iterable[Symbol.iterator] to be a function|number 1 is not iterable (cannot read property Symbol(Symbol.iterator))|{} is not iterable|o.list is not iterable|o[e] is not iterable|-2 is not iterable|true is not iterable|3 is not iterable|o[\"list\"] is not iterable|-1 is not iterable|number 1 is not iterable (cannot read property Symbol(Symbol.iterator))|number 1 is not iterable (cannot read property Symbol(Symbol.iterator))|(e , e , 1) is not iterable|{(intermediate value)(intermediate value)} is not iterable",
        ),
        (
            "stack overflow",
            "function f() { return f(); } try { f(); } catch (e) { console.log(e.name); }",
            "RangeError",
        ),
    ]);
    let error = run("throw new Error('uncaught');").expect_err("uncaught throws reach the host");
    assert_eq!(error, "uncaught");
}

#[test]
fn edge_cases_hold() {
    check(&[
        (
            "object super",
            "const base = { hi() { return 'base'; } }; const o = { __proto__: base, hi() { return super.hi() + '+'; } }; console.log(o.hi())",
            "base+",
        ),
        (
            "super property assignment",
            "class A {} class B extends A { set() { super.x = 1; super['y'] = 2; return this.x + this.y; } } console.log(new B().set())",
            "3",
        ),
        (
            "super in arrow",
            "class A { v() { return 'a'; } } class B extends A { v() { return (() => super.v())(); } } console.log(new B().v())",
            "a",
        ),
        (
            "inherited accessor receiver",
            "const proto = { get who() { return this.name; } }; const o = Object.create(proto); o.name = 'child'; console.log(o.who)",
            "child",
        ),
        (
            "inherited setter",
            "let seen; const proto = { set v(x) { seen = x; } }; const o = Object.create(proto); o.v = 9; console.log(seen, Object.keys(o).length)",
            "9 0",
        ),
        (
            "sloppy this",
            "function f() { return this === globalThis; } console.log(f())",
            "true",
        ),
        (
            "strict this",
            "function f() { 'use strict'; return this; } console.log(f())",
            "undefined",
        ),
        (
            "arrow arguments",
            "function f() { return (() => arguments.length)(); } console.log(f(1, 2))",
            "2",
        ),
        (
            "default scope",
            "function f(a, g = () => a) { a = 2; return g(); } console.log(f(1))",
            "2",
        ),
        (
            "toPrimitive",
            "const o = { [Symbol.toPrimitive](hint) { return hint === 'number' ? 42 : 'str'; } }; console.log(+o, `${o}`, o + '')",
            "42 str str",
        ),
        (
            "for of closures",
            "const fs = []; for (const x of [1, 2]) fs.push(() => x); for (const k in { a: 1, b: 2 }) fs.push(() => k); console.log(fs.map((f) => f()).join())",
            "1,2,a,b",
        ),
        (
            "iterator close on break",
            "let closed = 0; const it = { [Symbol.iterator]() { return { next: () => ({ value: 1, done: false }), return() { closed++; return {}; } }; } }; for (const v of it) break; const [a] = it; console.log(closed)",
            "2",
        ),
        (
            "finally in generator",
            "function* g() { try { yield 1; } finally { yield 'cleanup'; } } const it = g(); it.next(); console.log(it.return('x').value, it.next().value)",
            "cleanup x",
        ),
        (
            "host error in try",
            "try { document.createElement(); } catch (e) { console.log(e instanceof Error, typeof e.message); }",
            "true string",
        ),
        (
            "array holes",
            "const a = [1, , 3]; console.log(a.length, a[1], 1 in a)",
            "3 undefined false",
        ),
        (
            "array length",
            "const a = [1, 2, 3]; a.length = 1; console.log(a.join(), a.length)",
            "1 1",
        ),
        (
            "array expandos",
            "const a = [1]; a.label = 'x'; console.log(a.label, a.length)",
            "x 1",
        ),
        (
            "string index",
            "const s = 'héllo'; console.log(s[1], s.length, s['0'])",
            "é 5 h",
        ),
        (
            "exceptions in getters",
            "const o = { get bad() { throw new Error('getter'); } }; try { o.bad; } catch (e) { console.log(e.message); }",
            "getter",
        ),
        (
            "nested functions see globals",
            "var counter = 0; function bump() { counter++; } bump(); bump(); console.log(counter, window.counter)",
            "2 2",
        ),
        (
            "implicit globals",
            "function leak() { leaked = 5; } leak(); console.log(leaked)",
            "5",
        ),
        (
            "strict undeclared",
            "'use strict'; try { undeclaredVariable = 1; } catch (e) { console.log(e.name); }",
            "ReferenceError",
        ),
        (
            "let shadow in switch",
            "switch (1) { case 1: { let x = 'inner'; console.log(x); } }",
            "inner",
        ),
        (
            "async throw before await",
            "async function f() { throw 'early'; } let caught = false; f().catch(() => { caught = true; console.log('caught'); }); console.log('after', caught)",
            "after false
caught",
        ),
        (
            "promise resolve with promise",
            "const p = Promise.resolve(Promise.resolve('inner')); p.then(console.log)",
            "inner",
        ),
        (
            "then ignores non functions",
            "Promise.resolve(5).then(null).then(undefined, 1).then((v) => console.log(v))",
            "5",
        ),
        (
            "await in loop condition",
            "async function f() { let i = 0; while (await (i < 3)) i++; return i; } f().then(console.log)",
            "3",
        ),
        (
            "generator this",
            "const o = { *g() { yield this.v; }, v: 'ok' }; console.log(o.g().next().value)",
            "ok",
        ),
        (
            "getter setter pairs in classes",
            "class A { static #n = 0; static get n() { return A.#n; } static set n(v) { A.#n = v; } } A.n = 4; console.log(A.n)",
            "4",
        ),
        (
            "object spread getters",
            "const src = { get x() { return 'computed'; } }; const copy = { ...src }; console.log(Object.getOwnPropertyDescriptor(copy, 'x').value)",
            "computed",
        ),
        (
            "json roundtrip",
            "const v = JSON.parse(JSON.stringify({ a: [1, 'two', null, true], b: { c: 1.5 } })); console.log(v.a[1], v.b.c, v.a.length)",
            "two 1.5 4",
        ),
        (
            "console formatting",
            "console.log([1, [2, 3]], 1.50, -0, null, undefined, true)",
            "[ 1, [ 2, 3 ] ] 1.5 -0 null undefined true",
        ),
    ]);
}

#[test]
fn array_methods_follow_the_specification() {
    check(&[
        (
            "iteration",
            "const a = [3, 1, 2]; console.log(a.map((x) => x * 2).join(), a.filter((x) => x > 1).length, a.some((x) => x > 2), a.every((x) => x > 0), a.find((x) => x < 3), a.findIndex((x) => x === 2), a.findLast((x) => x > 0), a.findLastIndex((x) => x > 5))",
            "6,2,4 2 true true 1 2 2 -1",
        ),
        (
            "reduce",
            "console.log([1, 2, 3].reduce((s, x) => s + x), [1, 2, 3].reduce((s, x) => s + x, 10), ['a', 'b'].reduceRight((s, x) => s + x))",
            "6 16 ba",
        ),
        (
            "searching",
            "const a = [1, 2, NaN, 2]; console.log(a.indexOf(2), a.lastIndexOf(2), a.includes(NaN), a.indexOf(NaN), a.at(-1), [].at(0))",
            "1 3 true -1 2 undefined",
        ),
        (
            "slicing",
            "const a = [1, 2, 3, 4, 5]; console.log(a.slice(1, -1).join(), a.slice(-2).join(), a.concat([6], 7).length)",
            "2,3,4 4,5 7",
        ),
        (
            "splice",
            "const a = [1, 2, 3, 4]; const removed = a.splice(1, 2, 'x', 'y', 'z'); console.log(a.join(), removed.join(), a.toSpliced(0, 1).join(), a.length)",
            "1,x,y,z,4 2,3 x,y,z,4 5",
        ),
        (
            "stack and queue",
            "const a = [1]; a.push(2, 3); a.unshift(0); console.log(a.pop(), a.shift(), a.join())",
            "3 0 1,2",
        ),
        (
            "sort",
            "console.log([10, 9, 1, 100].sort().join(), [10, 9, 1, 100].sort((a, b) => a - b).join(), ['b', undefined, 'a'].sort().join())",
            "1,10,100,9 1,9,10,100 a,b,",
        ),
        (
            "stable sort",
            "const items = [{k: 1, v: 'a'}, {k: 0, v: 'b'}, {k: 1, v: 'c'}, {k: 0, v: 'd'}]; console.log(items.sort((x, y) => x.k - y.k).map((i) => i.v).join(''))",
            "bdac",
        ),
        (
            "inconsistent comparator",
            "const a = Array.from({ length: 50 }, (_, i) => i); a.sort(() => 1); console.log(a.length)",
            "50",
        ),
        (
            "reverse and fill",
            "console.log([1, 2, 3].reverse().join(), new Array(3).fill(0).join(), [1, 2, 3, 4].fill(9, 1, 3).join(), [1, 2, 3].toReversed().join())",
            "3,2,1 0,0,0 1,9,9,4 3,2,1",
        ),
        (
            "flat",
            "console.log([1, [2, [3, [4]]]].flat().length, [1, [2, [3, [4]]]].flat(Infinity).join(), [1, 2].flatMap((x) => [x, x * 10]).join())",
            "3 1,2,3,4 1,10,2,20",
        ),
        (
            "copyWithin and with",
            "console.log([1, 2, 3, 4, 5].copyWithin(0, 3).join(), [1, 2, 3].with(1, 'b').join())",
            "4,5,3,4,5 1,b,3",
        ),
        (
            "array-likes",
            "function f() { return Array.prototype.slice.call(arguments, 1).join('-'); } console.log(f(1, 2, 3), Array.prototype.map.call('abc', (c) => c.toUpperCase()).join(''))",
            "2-3 ABC",
        ),
        (
            "iteration helpers",
            "console.log([...['a', 'b'].keys()].join(), [...['a', 'b'].values()].join(), Array.isArray([]), Array.isArray({ length: 0 }))",
            "0,1 a,b true false",
        ),
        (
            "join cycles",
            "const a = [1]; a.push(a); console.log(a.join('-'), String([null, undefined, 1]))",
            "1- ,,1",
        ),
    ]);
}

#[test]
fn string_methods_follow_the_specification() {
    check(&[
        (
            "utf16 length",
            "const s = 'a\u{1F600}b'; console.log(s.length, s.charCodeAt(1), s.codePointAt(1), s.at(-1), [...s].length)",
            "4 55357 128512 b 3",
        ),
        (
            "slicing",
            "const s = 'Hello, world'; console.log(s.slice(-5), s.substring(5, 0), s.substr(7, 3), s.slice(3, 1) === '')",
            "world Hello wor true",
        ),
        (
            "searching",
            "const s = 'banana'; console.log(s.indexOf('an'), s.lastIndexOf('an'), s.includes('nan'), s.startsWith('ban'), s.endsWith('na'), s.indexOf(''), s.search(/n./))",
            "1 3 true true true 0 2",
        ),
        (
            "padding and repeat",
            "console.log('5'.padStart(3, '0'), 'ab'.padEnd(5, 'xy'), 'ha'.repeat(3), '|' + '  x '.trim() + '|' + ' y'.trimStart() + '|' + 'z '.trimEnd() + '|')",
            "005 abxyx hahaha |x|y|z|",
        ),
        (
            "normalization forms",
            "const e = 'caf\\u00e9'; console.log(e.normalize('NFD').length, e.normalize('NFD').normalize() === e, '\\ufb01'.normalize('NFKC'), '\\ufb01'.normalize('NFC').length, '\\u1e0b\\u0323'.normalize().codePointAt(0).toString(16)); try { e.normalize('nfc'); } catch (error) { console.log(error.name); }",
            "5 true fi 1 1e0d\nRangeError",
        ),
        (
            "case",
            "console.log('Straße'.toUpperCase(), 'ÀB'.toLowerCase(), 'i'.localeCompare('I'), 'a'.localeCompare('b'))",
            "STRASSE àb -1 -1",
        ),
        (
            "split",
            "console.log('a,b,,c'.split(',').length, 'abc'.split('').join('|'), 'a1b2c3'.split(/\\d/).join(), 'a, b ,c'.split(/\\s*,\\s*/).join('|'), 'one two'.split(' ', 1).join())",
            "4 a|b|c a,b,c, a|b|c one",
        ),
        (
            "replace strings",
            "console.log('aaa'.replace('a', 'b'), 'aaa'.replaceAll('a', 'b'), 'x-y'.replace('-', '$&$&'), 'abc'.replace('b', (m, i) => m.toUpperCase() + i))",
            "baa bbb x--y aB1c",
        ),
        (
            "replace patterns",
            "console.log('2024-01-15'.replace(/(\\d+)-(\\d+)-(\\d+)/, '$3/$2/$1'), 'a.b.c'.replace(/\\./g, '/'), 'John Smith'.replace(/(?<first>\\w+) (?<last>\\w+)/, '$<last>, $<first>'))",
            "15/01/2024 a/b/c Smith, John",
        ),
        (
            "replace callbacks",
            "console.log('the cat sat'.replace(/\\b(\\w)(\\w*)/g, (m, a, b) => a.toUpperCase() + b))",
            "The Cat Sat",
        ),
        (
            "match",
            "console.log('a1b22c333'.match(/\\d+/g).join(), 'xyz'.match(/q/), 'abc'.match(/(b)(c)/).index, 'k=v'.match(/(?<key>\\w)=(?<value>\\w)/).groups.value)",
            "1,22,333 null 1 v",
        ),
        (
            "matchAll",
            "const found = [...'a1b2'.matchAll(/[a-z](\\d)/g)].map((m) => m[1] + '@' + m.index); console.log(found.join())",
            "1@0,2@2",
        ),
        (
            "raw and fromCodePoint",
            "console.log(String.raw`a\\nb${1}`, String.fromCodePoint(128512) === '\u{1F600}', String.fromCharCode(72, 105))",
            "a\\nb1 true Hi",
        ),
        (
            "string iteration",
            "let n = 0; for (const ch of 'h\u{1F600}') n++; console.log(n)",
            "2",
        ),
    ]);
}

#[test]
fn regular_expressions_work() {
    check(&[
        (
            "test and exec",
            "const r = /(\\w+)@(\\w+)\\.com/; const m = r.exec('mail me@site.com now'); console.log(r.test('x@y.com'), m[0], m[1], m.index, m.input.length)",
            "true me@site.com me 5 20",
        ),
        (
            "global lastIndex",
            "const r = /o/g; const s = 'foo boo'; const seen = []; let m; while ((m = r.exec(s))) seen.push(m.index + ':' + r.lastIndex); console.log(seen.join(), r.lastIndex)",
            "1:2,2:3,5:6,6:7 0",
        ),
        (
            "sticky",
            "const r = /a/y; console.log(r.test('ba'), r.lastIndex, (r.lastIndex = 1, r.test('ba')), r.lastIndex)",
            "false 0 true 2",
        ),
        (
            "flags and source",
            "const r = new RegExp('a/b', 'gi'); console.log(r.source, r.flags, r.global, r.ignoreCase, r.multiline, String(r), /x/.sticky)",
            "a\\/b gi true true false /a\\/b/gi false",
        ),
        (
            "constructor from regexp",
            "const a = /x/g; const b = new RegExp(a, 'i'); console.log(b.flags, RegExp(a) === a, b instanceof RegExp)",
            "i true true",
        ),
        (
            "indices flag",
            "const m = /b(c)/d.exec('abc'); console.log(m.indices[0].join(), m.indices[1].join())",
            "1,3 2,3",
        ),
        (
            "unicode",
            "console.log(/^.$/u.test('\u{1F600}'), /^.$/.test('\u{1F600}'), /\\p{Lu}/u.test('É'), '\u{1F600}x'.match(/./gu).length)",
            "true false true 2",
        ),
        (
            "lookbehind",
            "console.log('$4 €5 $6'.match(/(?<=\\$)\\d/g).join())",
            "4,6",
        ),
        (
            "syntax errors",
            "try { new RegExp('('); } catch (e) { console.log(e.name); } try { new RegExp('a', 'gg'); } catch (e) { console.log(e.name); }",
            "SyntaxError\nSyntaxError",
        ),
        (
            "literal in loop",
            "let count = 0; for (let i = 0; i < 100; i++) { if (/^\\d+$/.test(String(i))) count++; } console.log(count)",
            "100",
        ),
        (
            "split with captures",
            "console.log('a1b2c'.split(/(\\d)/).join('|'))",
            "a|1|b|2|c",
        ),
        (
            "split at longer patterns",
            "console.log(JSON.stringify(['a\\r\\nb\\nc\\rd\\n'.split(/\\r\\n?|\\n/), 'xxabxxcxx'.split(/x*/), 'aXbxc'.split(/(x)|(X)/), 'foobar'.split(/(?<=o)/), 'foobar'.split(/$/), 'a1b22c'.split(/\\d+|$/, 2), 'ab'.split(/ab/)]))",
            r#"[["a","b","c","d",""],["","a","b","c",""],["a",null,"X","b","x",null,"c"],["fo","o","bar"],["foobar"],["a","b"],["",""]]"#,
        ),
        (
            "empty matches",
            "console.log('abc'.replace(/x*/g, '-'), 'abc'.split(/(?:)/u).join())",
            "-a-b-c- a,b,c",
        ),
    ]);
}

#[test]
fn numbers_math_and_json_work() {
    check(&[
        (
            "toFixed",
            "console.log((1.005).toFixed(2), (2.5).toFixed(0), (1234.5678).toFixed(1), (0).toFixed(2), (-1.5).toFixed(0), (1e21).toFixed(2))",
            "1.00 3 1234.6 0.00 -2 1e+21",
        ),
        (
            "toPrecision and toExponential",
            "console.log((123.456).toPrecision(4), (0.00001234).toPrecision(2), (123456).toExponential(2), (255).toString(2), (0.5).toString(16))",
            "123.5 0.000012 1.23e+5 11111111 0.8",
        ),
        (
            "toLocaleString",
            "console.log((1234567.891).toLocaleString(), (0.5).toLocaleString())",
            "1,234,567.891 0.5",
        ),
        (
            "parsing",
            "console.log(parseInt('42px'), parseInt('0x1A'), parseInt('101', 2), parseFloat('3.14abc'), parseInt(''), isNaN('abc'), isFinite('12'), Number.parseFloat === parseFloat)",
            "42 26 5 3.14 NaN true true true",
        ),
        (
            "math",
            "console.log(Math.max(1, 5, 3), Math.min(), Math.round(-2.5), Math.round(2.5), Math.sign(-3), Math.trunc(-4.7), Math.hypot(3, 4), Math.cbrt(27), Math.clz32(1), Math.imul(3, 4))",
            "5 Infinity -2 3 -1 -4 5 3 31 12",
        ),
        (
            "random range",
            "let ok = true; for (let i = 0; i < 1000; i++) { const r = Math.random(); if (r < 0 || r >= 1) ok = false; } console.log(ok, Math.PI.toFixed(5))",
            "true 3.14159",
        ),
        (
            "stringify",
            "console.log(JSON.stringify({ a: [1, 'x', null, undefined, () => 1], b: undefined, c: true, d: NaN }), JSON.stringify('he said \"hi\"\\n'), JSON.stringify(undefined))",
            "{\"a\":[1,\"x\",null,null,null],\"c\":true,\"d\":null} \"he said \\\"hi\\\"\\n\" undefined",
        ),
        (
            "stringify indentation",
            "console.log(JSON.stringify({ a: 1, b: [1, 2] }, null, 2))",
            "{\n  \"a\": 1,\n  \"b\": [\n    1,\n    2\n  ]\n}",
        ),
        (
            "stringify replacer",
            "console.log(JSON.stringify({ a: 1, b: 2, c: { a: 3 } }, ['a', 'c']), JSON.stringify({ a: 1, b: 'x' }, (k, v) => typeof v === 'number' ? v * 10 : v))",
            "{\"a\":1,\"c\":{\"a\":3}} {\"a\":10,\"b\":\"x\"}",
        ),
        (
            "toJSON",
            "const o = { toJSON(key) { return 'custom:' + key; } }; console.log(JSON.stringify({ o }), JSON.stringify([o]))",
            "{\"o\":\"custom:o\"} [\"custom:0\"]",
        ),
        (
            "circular",
            "const o = {}; o.self = o; try { JSON.stringify(o); } catch (e) { console.log(e.name); }",
            "TypeError",
        ),
        (
            "reviver",
            "const v = JSON.parse('{\"a\":1,\"b\":{\"c\":2}}', (k, v) => typeof v === 'number' ? v + 1 : v); console.log(v.a, v.b.c)",
            "2 3",
        ),
    ]);
}

#[test]
fn console_promises_and_timers_work() {
    check(&[
        (
            "console inspection",
            "console.log({ a: 1, b: 'two', c: [1, { d: null }] }, 'plain', [function named() {}], new Error('boom'))",
            "{ a: 1, b: 'two', c: [ 1, { d: null } ] } plain [ [Function: named] ] Error: boom",
        ),
        (
            "console format",
            "console.log('%s has %d items costing %f', 'cart', 3.7, '2.5', 'extra')",
            "cart has 3 items costing 2.5 extra",
        ),
        (
            "console groups and counts",
            "console.group('outer'); console.info('inside'); console.groupEnd(); console.count(); console.count(); console.warn('w'); console.error('e')",
            "outer\n  inside\ndefault: 1\ndefault: 2\nw\ne",
        ),
        (
            "console assert",
            "console.assert(1 === 2, 'math is broken'); console.assert(true, 'never')",
            "Assertion failed: math is broken",
        ),
        (
            "promise all",
            "Promise.all([1, Promise.resolve(2), new Promise((r) => setTimeout(() => r(3), 5))]).then((v) => console.log(v.join()))",
            "1,2,3",
        ),
        (
            "promise all rejects",
            "Promise.all([Promise.resolve(1), Promise.reject(new Error('no'))]).catch((e) => console.log(e.message))",
            "no",
        ),
        (
            "allSettled",
            "Promise.allSettled([Promise.resolve(1), Promise.reject('x')]).then((r) => console.log(r.map((s) => s.status + ':' + (s.value ?? s.reason)).join()))",
            "fulfilled:1,rejected:x",
        ),
        (
            "race and any",
            "Promise.race([new Promise((r) => setTimeout(() => r('slow'), 10)), Promise.resolve('fast')]).then(console.log); Promise.any([Promise.reject(1), Promise.resolve('any')]).then(console.log); Promise.any([Promise.reject(1)]).catch((e) => console.log(e.name, e.errors.length))",
            "fast\nany\nAggregateError 1",
        ),
        (
            "finally",
            "Promise.resolve('v').finally(() => console.log('cleanup')).then(console.log); Promise.reject(new Error('r')).finally(() => {}).catch((e) => console.log(e.message))",
            "cleanup\nv\nr",
        ),
        (
            "withResolvers",
            "const { promise, resolve } = Promise.withResolvers(); promise.then(console.log); resolve('done')",
            "done",
        ),
        (
            "queueMicrotask ordering",
            "setTimeout(() => console.log('timeout'), 0); queueMicrotask(() => console.log('micro')); Promise.resolve().then(() => console.log('promise')); console.log('sync')",
            "sync\nmicro\npromise\ntimeout",
        ),
    ]);
}

#[test]
fn collections_follow_the_specification() {
    check(&[
        (
            "map basics",
            "const m = new Map([['a', 1], [NaN, 'nan'], [0, 'zero']]); m.set('b', 2).set('a', 3); console.log(m.size, m.get('a'), m.get(NaN), m.get(-0), m.has('c'), [...m.keys()].join(), m.delete('b'), m.size)",
            "4 3 nan zero false a,NaN,0,b true 3",
        ),
        (
            "map identity keys",
            "const k1 = {}, k2 = {}; const m = new Map(); m.set(k1, 'one').set(k2, 'two'); console.log(m.get(k1), m.get(k2), m.get({}))",
            "one two undefined",
        ),
        (
            "live iteration",
            "const m = new Map([[1, 'a']]); const seen = []; for (const [k] of m) { seen.push(k); if (k < 3) m.set(k + 1, 'x'); } console.log(seen.join())",
            "1,2,3",
        ),
        (
            "delete during iteration",
            "const s = new Set([1, 2, 3, 4]); const seen = []; for (const v of s) { seen.push(v); s.delete(v + 1); } console.log(seen.join(), s.size)",
            "1,3 2",
        ),
        (
            "set operations",
            "const a = new Set([1, 2, 3]), b = new Set([2, 3, 4]); console.log([...a.union(b)].join(), [...a.intersection(b)].join(), [...a.difference(b)].join(), [...a.symmetricDifference(b)].join(), a.isSubsetOf(new Set([1, 2, 3, 4])), a.isDisjointFrom(new Set([9])))",
            "1,2,3,4 2,3 1 1,4 true true",
        ),
        (
            "forEach and entries",
            "const out = []; new Map([['x', 1]]).forEach((v, k, map) => out.push(k + v + map.size)); new Set(['y']).forEach((v, k) => out.push(v + k)); console.log(out.join(), JSON.stringify([...new Set(['a']).entries()]))",
            "x11,yy [[\"a\",\"a\"]]",
        ),
        (
            "subclass",
            "class Counter extends Map { inc(k) { this.set(k, (this.get(k) || 0) + 1); return this; } } const c = new Counter(); c.inc('a').inc('a'); console.log(c.get('a'), c instanceof Map, c instanceof Counter)",
            "2 true true",
        ),
        (
            "weak collections",
            "const wm = new WeakMap(); const key = {}; wm.set(key, 'v'); const ws = new WeakSet([key]); console.log(wm.get(key), wm.has({}), ws.has(key)); try { wm.set(1, 2); } catch (e) { console.log(e.name); }",
            "v false true\nTypeError",
        ),
        (
            "weak ref",
            "const target = { n: 1 }; const ref = new WeakRef(target); console.log(ref.deref().n)",
            "1",
        ),
        (
            "groupBy",
            "const g = Object.groupBy([1, 2, 3, 4], (n) => n % 2 ? 'odd' : 'even'); const m = Map.groupBy(['a', 'bb', 'c'], (s) => s.length); console.log(g.odd.join(), g.even.join(), m.get(1).join())",
            "1,3 2,4 a,c",
        ),
        (
            "structured clone",
            "const copy = structuredClone(new Map([['k', new Set([1])]])); console.log(copy instanceof Map, copy.get('k').has(1))",
            "true true",
        ),
        (
            "inspection",
            "console.log(new Map([['a', 1]]), new Set([1, 'x']))",
            "Map(1) { 'a' => 1 } Set(2) { 1, 'x' }",
        ),
    ]);
}

#[test]
fn dates_follow_the_specification() {
    check(&[
        (
            "utc fields",
            "const d = new Date(Date.UTC(2024, 0, 15, 10, 30, 45, 123)); console.log(d.getUTCFullYear(), d.getUTCMonth(), d.getUTCDate(), d.getUTCDay(), d.getUTCHours(), d.getUTCMinutes(), d.getUTCSeconds(), d.getUTCMilliseconds())",
            "2024 0 15 1 10 30 45 123",
        ),
        (
            "iso",
            "const d = new Date('2024-02-29T12:00:00Z'); console.log(d.toISOString(), d.getTime(), JSON.stringify({ d }))",
            "2024-02-29T12:00:00.000Z 1709208000000 {\"d\":\"2024-02-29T12:00:00.000Z\"}",
        ),
        (
            "local is utc without a zone",
            "const d = new Date(2024, 0, 15, 8, 5); console.log(d.toString(), d.getTimezoneOffset(), d.getHours())",
            "Mon Jan 15 2024 08:05:00 GMT+0000 (Coordinated Universal Time) 0 8",
        ),
        (
            "setters roll over",
            "const d = new Date(Date.UTC(2024, 0, 31)); d.setUTCMonth(1); console.log(d.toISOString()); d.setUTCDate(0); console.log(d.toISOString()); d.setUTCHours(48); console.log(d.toISOString())",
            "2024-03-02T00:00:00.000Z\n2024-02-29T00:00:00.000Z\n2024-03-02T00:00:00.000Z",
        ),
        (
            "parsing",
            "console.log(Date.parse('2024-01-15'), Date.parse('Mon, 15 Jan 2024 00:00:00 GMT'), isNaN(Date.parse('garbage')), new Date('2024-01-15T10:00:00+02:00').toISOString())",
            "1705276800000 1705276800000 true 2024-01-15T08:00:00.000Z",
        ),
        (
            "invalid dates",
            "const d = new Date('nope'); console.log(String(d), isNaN(d), d.getFullYear()); try { d.toISOString(); } catch (e) { console.log(e.name); }",
            "Invalid Date true NaN\nRangeError",
        ),
        (
            "arithmetic and comparison",
            "const a = new Date(1000), b = new Date(3000); console.log(b - a, a < b, +a, `${new Date(0).toUTCString()}`)",
            "2000 true 1000 Thu, 01 Jan 1970 00:00:00 GMT",
        ),
        (
            "locale strings",
            "const d = new Date(Date.UTC(2024, 6, 4, 15, 4, 5)); console.log(d.toLocaleDateString(), d.toLocaleTimeString(), d.toLocaleString())",
            "7/4/2024 3:04:05 PM 7/4/2024, 3:04:05 PM",
        ),
        (
            "now moves with the clock",
            "const start = Date.now(); setTimeout(() => console.log(Date.now() - start >= 50), 50)",
            "true",
        ),
        (
            "two-digit years",
            "console.log(new Date(99, 0).getFullYear(), new Date(Date.UTC(2024, 0)).getUTCFullYear())",
            "1999 2024",
        ),
    ]);
}

#[test]
fn proxies_and_reflect_work() {
    check(&[
        (
            "get trap",
            "const p = new Proxy({ a: 1 }, { get(t, k, r) { return k in t ? t[k] * 10 : 'missing:' + String(k); } }); console.log(p.a, p.b)",
            "10 missing:b",
        ),
        (
            "set and has traps",
            "const log = []; const p = new Proxy({}, { set(t, k, v) { log.push(k + '=' + v); t[k] = v; return true; }, has(t, k) { return k.startsWith('x'); } }); p.x = 1; p.y = 2; console.log(log.join(), 'xyz' in p, 'abc' in p)",
            "x=1,y=2 true false",
        ),
        (
            "ownKeys",
            "const p = new Proxy({ a: 1, b: 2 }, { ownKeys(t) { return ['b', 'a']; } }); console.log(Object.keys(p).join(), JSON.stringify(p))",
            "b,a {\"b\":2,\"a\":1}",
        ),
        (
            "deleteProperty",
            "const t = { a: 1 }; const p = new Proxy(t, { deleteProperty(target, k) { delete target[k]; return true; } }); delete p.a; console.log('a' in t)",
            "false",
        ),
        (
            "function proxies",
            "const f = new Proxy(function (a, b) { return a + b; }, { apply(t, thisArg, args) { return t(...args) * 2; } }); console.log(f(1, 2), typeof f)",
            "6 function",
        ),
        (
            "construct trap",
            "class A { constructor(x) { this.x = x; } } const P = new Proxy(A, { construct(t, args) { return new t(args[0] + 1); } }); console.log(new P(1).x)",
            "2",
        ),
        (
            "forwarding",
            "const target = { greet() { return 'hi ' + this.name; }, name: 'target' }; const p = new Proxy(target, {}); p.extra = 1; console.log(p.greet(), target.extra, Object.getPrototypeOf(p) === Object.prototype)",
            "hi target 1 true",
        ),
        (
            "reactive pattern",
            "const deps = []; function reactive(o) { return new Proxy(o, { get(t, k, r) { deps.push(k); return Reflect.get(t, k, r); }, set(t, k, v, r) { const ok = Reflect.set(t, k, v, r); deps.push('set:' + k); return ok; } }); } const state = reactive({ count: 0 }); state.count++; console.log(state.count, deps.join())",
            "1 count,set:count,count",
        ),
        (
            "revocable",
            "const { proxy, revoke } = Proxy.revocable({}, {}); proxy.a = 1; revoke(); try { proxy.a; } catch (e) { console.log(e.name); }",
            "TypeError",
        ),
        (
            "reflect",
            "const o = {}; Reflect.defineProperty(o, 'x', { value: 1, enumerable: true }); console.log(Reflect.has(o, 'x'), Reflect.ownKeys({ a: 1, [Symbol.iterator]: 2 }).length, Reflect.getPrototypeOf([]) === Array.prototype, Reflect.apply(Math.max, null, [1, 3, 2]), Reflect.construct(Date, [0]).getTime())",
            "true 2 true 3 0",
        ),
        (
            "reflect set receiver",
            "const proto = { set v(x) { this._v = x; } }; const target = Object.create(proto); const receiver = {}; Reflect.set(target, 'v', 5, receiver); console.log(receiver._v, target._v)",
            "5 undefined",
        ),
    ]);
}

#[test]
fn binary_data_and_text_encoding_work() {
    check(&[
        (
            "typed array kinds",
            "const i8 = new Int8Array([127, 128, -129]); const u8c = new Uint8ClampedArray([300, -5, 1.5]); const f32 = new Float32Array([0.1]); console.log(i8.join(), u8c.join(), f32[0] === Math.fround(0.1), Int32Array.BYTES_PER_ELEMENT)",
            "127,-128,127 255,0,2 true 4",
        ),
        (
            "shared buffers",
            "const buffer = new ArrayBuffer(8); const bytes = new Uint8Array(buffer); const words = new Uint32Array(buffer); words[0] = 0x01020304; console.log(bytes[0], bytes[3], buffer.byteLength, new Uint16Array(buffer, 2, 1)[0])",
            "4 1 8 258",
        ),
        (
            "subarray and slice",
            "const a = new Uint8Array([1, 2, 3, 4, 5]); const view = a.subarray(1, 3); view[0] = 9; const copy = a.slice(3); copy[0] = 0; console.log(a.join(), view.length, copy.join(), view.byteOffset)",
            "1,9,3,4,5 2 0,5 1",
        ),
        (
            "array methods",
            "const f = new Float64Array([3, 1, 2]); console.log(f.map((x) => x * 2).join(), f.filter((x) => x > 1).length, f.reduce((s, x) => s + x), f.indexOf(2), [...f.sort()].join(), f instanceof Float64Array, Object.prototype.toString.call(f))",
            "6,2,4 2 6 2 1,2,3 true [object Float64Array]",
        ),
        (
            "from and set",
            "const a = Int16Array.from([1, 2, 3], (x) => x * -1); const b = new Int16Array(5); b.set(a, 2); console.log(a.join(), b.join(), Uint8Array.of(1, 2).length)",
            "-1,-2,-3 0,0,-1,-2,-3 2",
        ),
        (
            "data view",
            "const view = new DataView(new ArrayBuffer(8)); view.setInt16(0, -2); view.setFloat32(4, 1.5, true); console.log(view.getInt16(0), view.getUint8(0), view.getUint8(1), view.getFloat32(4, true), ArrayBuffer.isView(view))",
            "-2 255 254 1.5 true",
        ),
        (
            "text encoding",
            "const bytes = new TextEncoder().encode('hé€'); console.log(bytes.length, bytes.join(), new TextDecoder().decode(bytes), new TextDecoder('latin1').decode(new Uint8Array([0x80, 0x41])))",
            "6 104,195,169,226,130,172 hé€ €A",
        ),
        (
            "streaming decode",
            "const d = new TextDecoder(); const part = new TextEncoder().encode('€'); console.log(JSON.stringify(d.decode(part.subarray(0, 2), { stream: true }) + '|' + d.decode(part.subarray(2))))",
            "\"|€\"",
        ),
        (
            "fatal decode",
            "try { new TextDecoder('utf-8', { fatal: true }).decode(new Uint8Array([0xff])); } catch (e) { console.log(e.name); }",
            "TypeError",
        ),
        (
            "encodeInto",
            "const target = new Uint8Array(4); const result = new TextEncoder().encodeInto('aé€', target); console.log(result.read, result.written, target.join())",
            "2 3 97,195,169,0",
        ),
        (
            "binary body",
            "new Response(new Uint16Array([0x6968])).text().then(console.log)",
            "hi",
        ),
    ]);
}

#[test]
fn intl_formats_numbers_dates_and_plurals() {
    check(&[
        (
            "number format",
            "console.log(new Intl.NumberFormat('en-US').format(1234567.891), new Intl.NumberFormat('de-DE').format(1234.5), (1234.5).toLocaleString('en-US', { minimumFractionDigits: 2 }))",
            "1,234,567.891 1.234,5 1,234.50",
        ),
        (
            "currency and percent",
            "console.log(new Intl.NumberFormat('en-US', { style: 'currency', currency: 'USD' }).format(-3.5), new Intl.NumberFormat('de-DE', { style: 'currency', currency: 'EUR' }).format(10), new Intl.NumberFormat('en', { style: 'percent' }).format(0.256), new Intl.NumberFormat('en', { style: 'currency', currency: 'JPY' }).format(1234.5))",
            "-$3.50 10,00\u{a0}€ 26% ¥1,235",
        ),
        (
            "bound format",
            "const f = new Intl.NumberFormat('en', { maximumFractionDigits: 1 }).format; console.log([1.25, 2.04].map(f).join('|'))",
            "1.3|2",
        ),
        (
            "date format",
            "const d = new Date(Date.UTC(2024, 0, 15, 15, 4, 5)); console.log(new Intl.DateTimeFormat('en-US', { timeZone: 'UTC' }).format(d), new Intl.DateTimeFormat('en-US', { dateStyle: 'long', timeZone: 'UTC' }).format(d), new Intl.DateTimeFormat('de-DE', { day: 'numeric', month: 'long', year: 'numeric', timeZone: 'UTC' }).format(d))",
            "1/15/2024 January 15, 2024 15. Januar 2024",
        ),
        (
            "date components",
            "const d = new Date(Date.UTC(2024, 6, 4, 9, 30)); console.log(d.toLocaleDateString('en-US', { weekday: 'long', month: 'short', day: 'numeric' }), d.toLocaleTimeString('en-US', { hour: 'numeric', minute: '2-digit' }), d.toLocaleString('en-GB', { timeZone: 'UTC' }))",
            "Thursday, Jul 4 9:30 AM 04/07/2024, 09:30:00",
        ),
        (
            "plural rules",
            "const p = new Intl.PluralRules('en-US'); const o = new Intl.PluralRules('en-US', { type: 'ordinal' }); console.log(p.select(1), p.select(2), o.select(22), o.select(13))",
            "one other two other",
        ),
        (
            "relative time",
            "const r = new Intl.RelativeTimeFormat('en', { numeric: 'auto' }); console.log(r.format(-1, 'day'), r.format(2, 'weeks'), new Intl.RelativeTimeFormat('en').format(-3, 'month'))",
            "yesterday in 2 weeks 3 months ago",
        ),
        (
            "collator",
            "const names = ['item10', 'Item2', 'item1']; names.sort(new Intl.Collator('en', { numeric: true, sensitivity: 'base' }).compare); console.log(names.join())",
            "item1,Item2,item10",
        ),
    ]);
}

#[test]
fn bigints_follow_the_specification() {
    check(&[
        (
            "arithmetic",
            "console.log(String(2n ** 64n), (10n / 3n) + '', String(-7n % 3n), String(123456789012345678901234567890n * 2n), typeof 1n)",
            "18446744073709551616 3 -1 246913578024691357802469135780 bigint",
        ),
        (
            "literals",
            "console.log(String(0xffn), String(0b101n), String(0o17n), String(1_000n))",
            "255 5 15 1000",
        ),
        (
            "comparison",
            "console.log(1n == 1, 1n === 1, 2n > 1, 1n < 1.5, 10n > '9', 0n == '', [3n, 1n, 2n].sort().join())",
            "true false true true true true 1,2,3",
        ),
        (
            "mixing throws",
            "try { 1n + 1; } catch (e) { console.log(e.name); } try { Math.max(1n); } catch (e) { console.log(e.name); } try { +1n; } catch (e) { console.log(e.name); }",
            "TypeError\nTypeError\nTypeError",
        ),
        (
            "conversions",
            "console.log(String(BigInt(42)), String(BigInt('0x10')), Number(2n ** 53n + 1n), `${10n}`, 5n + 'px', BigInt(true) + 0n)",
            "42 16 9007199254740992 10 5px 1n",
        ),
        (
            "conversion errors",
            "try { BigInt(1.5); } catch (e) { console.log(e.name); } try { BigInt('x'); } catch (e) { console.log(e.name); } try { new BigInt(1); } catch (e) { console.log(e.name); }",
            "RangeError\nSyntaxError\nTypeError",
        ),
        (
            "bitwise",
            "console.log(String(5n & 3n), String(-1n | 4n), String(~5n), String(1n << 70n), String(-9n >> 1n), String(BigInt.asIntN(8, 255n)), String(BigInt.asUintN(64, -1n)))",
            "1 -1 -6 1180591620717411303424 -5 -1 18446744073709551615",
        ),
        (
            "increment and negate",
            "let x = 9007199254740993n; x++; x--; --x; console.log(String(x), String(-x))",
            "9007199254740992 -9007199254740992",
        ),
        (
            "methods",
            "console.log((255n).toString(16), (-10n).toString(2), Object.prototype.toString.call(1n), (5n).valueOf() === 5n)",
            "ff -1010 [object BigInt] true",
        ),
        (
            "json",
            "try { JSON.stringify({ n: 1n }); } catch (e) { console.log(e.name); } BigInt.prototype.toJSON = function () { return this.toString(); }; console.log(JSON.stringify({ n: 7n }))",
            "TypeError\n{\"n\":\"7\"}",
        ),
        (
            "collections and typed arrays",
            "const m = new Map([[1n, 'a']]); const big = new BigInt64Array([-1n, 2n ** 63n]); const ubig = new BigUint64Array(1); ubig[0] = -1n; console.log(m.get(1n), String(big[0]), String(big[1]), String(ubig[0]), new DataView(big.buffer).getBigInt64(0, true) === -1n)",
            "a -1 -9223372036854775808 18446744073709551615 true",
        ),
        ("console", "console.log(10n, [1n])", "10n [ 1n ]"),
    ]);
}

#[test]
fn global_eval_runs_in_the_global_scope() {
    check(&[
        (
            "completion value",
            "console.log(eval('1 + 1'), eval('if (true) { 3 } else { 4 }'), eval('var q = 5; q * 2'), eval('1; if (false) 2'), eval('1; var z;'), eval('do { 3; break; } while (0)'), eval('try { 4 } finally { 5 }'), eval('let i = 0; while (i < 3) i++'))",
            "2 3 10 undefined 1 3 4 2",
        ),
        (
            "declarations become globals",
            "(function () { var local = 1; (0, eval)('var leaked = typeof local'); })(); console.log(leaked, globalThis.leaked)",
            "undefined undefined",
        ),
        (
            "non-strings pass through",
            "const o = {}; console.log(eval(o) === o, eval(7), eval(), eval.length, eval.name)",
            "true 7 undefined 1 eval",
        ),
        (
            "syntax errors",
            "try { eval('let = ;'); } catch (e) { console.log(e instanceof SyntaxError) }",
            "true",
        ),
        (
            "arrows and promises keep the completion slot in range",
            "const first = eval('(() => { const app = typeof window !== \"undefined\" ? 1 : 0; return { rows: app, ready: true }; })()'); const second = eval('Promise.resolve(1).then(() => 2); 7'); console.log(first.rows, first.ready, second)",
            "1 true 7",
        ),
    ]);
}

#[test]
fn anonymous_classes_take_the_name_they_are_bound_to() {
    check(&[(
        "class names",
        "var A = class {}; var B = class { constructor() {} }; let C = class { m() {} }; const o = { D: class { constructor() {} } }; class E { constructor() {} } console.log(A.name, B.name, C.name, o.D.name, E.name, (class { constructor() {} }).name === '')",
        "A B C D E true",
    )]);
}

#[test]
fn eval_declares_its_own_lexical_environment() {
    check(&[
        (
            "lexical bindings exist before they initialize",
            "try { eval('typeof x; let x;'); console.log('no throw') } catch (e) { console.log('threw', e instanceof ReferenceError) }",
            "threw true",
        ),
        (
            "const bindings too, from an indirect eval",
            "try { (0, eval)('typeof y; const y = null;'); console.log('no throw') } catch (e) { console.log('threw', e instanceof ReferenceError) }",
            "threw true",
        ),
        (
            "class bindings too",
            "try { (0, eval)('typeof C; class C {};'); console.log('no throw') } catch (e) { console.log('threw', e instanceof ReferenceError) }",
            "threw true",
        ),
        (
            "sloppy vars still become globals",
            "eval('var leaked = 1'); console.log(this.leaked)",
            "1",
        ),
        (
            "strict vars stay in the eval",
            "console.log((function () { 'use strict'; eval('var sv = 1'); return typeof this.sv; }).call(this))",
            "undefined",
        ),
        (
            "strict functions stay in the eval",
            "console.log((function () { 'use strict'; eval('function ef(){}'); return typeof this.ef; }).call(this))",
            "undefined",
        ),
        (
            "a direct eval in strict code is strict",
            "console.log((function () { 'use strict'; try { eval('_u = 11;'); return 'no throw' } catch (e) { return e instanceof ReferenceError ? 'threw' : 'other ' + e } })())",
            "threw",
        ),
        (
            "an indirect eval in strict code stays sloppy",
            "console.log((function () { 'use strict'; try { (0, eval)('iw = 5;'); return 'no throw' } catch (e) { return 'threw' } })(), this.iw)",
            "no throw 5",
        ),
        (
            "functions conflicting with a restricted global throw",
            "let caught = 'none'; try { eval('function shouldNotBeDefined(){} function NaN(){}'); } catch (e) { caught = e instanceof TypeError ? 'TypeError' : 'other' } console.log(typeof this.shouldNotBeDefined, caught)",
            "undefined TypeError",
        ),
        (
            "vars conflicting with a restricted global throw",
            "try { eval('var shouldNotBeDefined; function NaN(){}'); } catch (e) { } console.log(typeof this.shouldNotBeDefined)",
            "undefined",
        ),
    ]);
}

#[test]
fn declarations_reject_what_the_spec_rejects_early() {
    check(&[
        (
            "a block's lexical declarations are distinct",
            "{ let f = 1; { let f = 2; } console.log(f) }",
            "1",
        ),
        (
            "duplicate lexical names in a block",
            "try { eval('{ let f; const f; }'); console.log('no throw') } catch (e) { console.log('threw', e instanceof SyntaxError) }",
            "threw true",
        ),
        (
            "a block's function is lexical",
            "try { eval('{ function f() {} let f; }'); console.log('no throw') } catch (e) { console.log('threw', e instanceof SyntaxError) }",
            "threw true",
        ),
        (
            "a var hoisted out of a nested statement collides with a block's let",
            "try { eval('{ let f; if (1) var f; }'); console.log('no throw') } catch (e) { console.log('threw', e instanceof SyntaxError) }",
            "threw true",
        ),
        (
            "a block's function still compiles alone",
            "{ function f() { return 3; } } console.log(f())",
            "3",
        ),
        (
            "switch clauses share one scope",
            "try { eval('switch (0) { case 1: let f; default: let f; }'); console.log('no throw') } catch (e) { console.log('threw', e instanceof SyntaxError) }",
            "threw true",
        ),
        (
            "a switch's function is lexical across clauses",
            "try { eval('switch (0) { case 1: function f() {} default: var f; }'); console.log('no throw') } catch (e) { console.log('threw', e instanceof SyntaxError) }",
            "threw true",
        ),
        (
            "parameters collide with the body's lexicals",
            "try { eval('function f(a) { let a; }'); console.log('no throw') } catch (e) { console.log('threw', e instanceof SyntaxError) }",
            "threw true",
        ),
        (
            "duplicate parameters stay legal in a sloppy function",
            "function f(a, a) { return a; } console.log(f(1, 2))",
            "2",
        ),
        (
            "a catch parameter is one scope with its block",
            "try { eval('try {} catch (e) { let e; }'); console.log('no throw') } catch (e) { console.log('threw', e instanceof SyntaxError) }",
            "threw true",
        ),
        (
            "a destructured catch parameter may not repeat a name",
            "try { eval('try {} catch ({ e, e }) {}'); console.log('no throw') } catch (e) { console.log('threw', e instanceof SyntaxError) }",
            "threw true",
        ),
        (
            "a script's functions are vars and may repeat",
            "eval('function f() {} var f;'); console.log(typeof f)",
            "function",
        ),
        (
            "a script's let collides with a hoisted function",
            "try { eval('function f() {} let f;'); console.log('no throw') } catch (e) { console.log('threw', e instanceof SyntaxError) }",
            "threw true",
        ),
        (
            "strict mode refuses to bind eval",
            "console.log((function () { 'use strict'; try { return eval('(function () { var eval; })') ? 'no throw' : 'x' } catch (e) { return 'threw ' + (e instanceof SyntaxError) } })())",
            "threw true",
        ),
        (
            "strict mode refuses to bind arguments as a parameter",
            "console.log((function () { 'use strict'; try { return eval('(function (arguments) {})') ? 'eval ran' : 'x' } catch (e) { return 'threw ' + (e instanceof SyntaxError) } })())",
            "threw true",
        ),
        (
            "sloppy mode still binds eval",
            "function eval() { return 1; } console.log(eval())",
            "1",
        ),
    ]);
}

#[test]
fn array_methods_take_primitive_receivers() {
    check(&[
        (
            "reduce over a boolean keeps its initial value",
            "let calls = 0; const r = Array.prototype.reduce.call(false, function () { calls++; }, 1); console.log(r, calls)",
            "1 0",
        ),
        (
            "reduce over a number keeps its initial value",
            "console.log(Array.prototype.reduce.call(2.5, function () { return 9; }, 7))",
            "7",
        ),
        (
            "reduce over a number without an initial value throws",
            "try { Array.prototype.reduce.call(2.5, function () {}); console.log('no throw') } catch (e) { console.log('threw', e instanceof TypeError) }",
            "threw true",
        ),
        (
            "map over a number maps nothing",
            "console.log(Array.prototype.map.call(11, function (v) { return v; }).length)",
            "0",
        ),
        (
            "filter over a boolean filters nothing",
            "console.log(Array.prototype.filter.call(true, function () { return true; }).length)",
            "0",
        ),
        (
            "includes over a symbol finds nothing",
            "console.log(Array.prototype.includes.call(Symbol('s'), 'x'))",
            "false",
        ),
        (
            "forEach over a bigint visits nothing",
            "let visits = 0; Array.prototype.forEach.call(10n, function () { visits++; }); console.log(visits)",
            "0",
        ),
        (
            "a string receiver still iterates its characters",
            "console.log(Array.prototype.reduce.call('abc', function (a, c) { return a + c; }, ''))",
            "abc",
        ),
        (
            "the callback's receiver is the primitive's wrapper",
            r#"
function isBoolean(prev, cur, idx, obj) { return obj instanceof Boolean; }
Boolean.prototype[0] = true;
Boolean.prototype.length = 1;
console.log(Array.prototype.reduce.call(false, isBoolean, 1));
"#,
            "true",
        ),
        (
            "and every other callback method agrees",
            r#"
Number.prototype[0] = 3;
Number.prototype.length = 1;
let seen = [];
Array.prototype.forEach.call(4, function (v, i, o) { seen.push(o instanceof Number, v); });
console.log(seen.join(" "));
"#,
            "true 3",
        ),
    ]);
}

#[test]
fn direct_eval_declares_in_its_caller() {
    check(&[
        (
            "an arrow's arguments appear from the eval",
            "const f = (p = eval(\"var arguments = 'param'\")) => arguments; console.log(f(), globalThis.arguments)",
            "param undefined",
        ),
        (
            "a function's var lands in its scope",
            "function g() { eval('var x = 41; x++;'); return x; } console.log(g())",
            "42",
        ),
        (
            "an existing arguments binding is assigned, not recreated",
            "function h() { var arguments = 'old'; eval('var arguments = \"new\"'); return arguments; } console.log(h())",
            "new",
        ),
        (
            "a strict caller keeps the eval's vars to itself",
            "function s() { 'use strict'; eval('var sv = 5'); return typeof sv; } console.log(s())",
            "undefined",
        ),
        (
            "a closure made after sees the eval's binding",
            "function c() { eval('var e = 7;'); return () => e; } console.log(c()())",
            "7",
        ),
        (
            "an eval's function is callable by name",
            "function k() { eval('function inner() { return \"ok\" }'); return inner(); } console.log(k())",
            "ok",
        ),
        (
            "the eval's var shadows the global for the caller",
            "var g = 'global'; function m() { eval('var g = \"inner\"'); return g; } console.log(m(), g)",
            "inner global",
        ),
        (
            "the eval still returns its completion value",
            "function n() { var q = eval('2; 3; q = 5;'); return [q, typeof q].join(' '); } console.log(n())",
            "5 number",
        ),
        (
            "a parameter expression's closure misses the body's var",
            "var x = 'outside'; var probeParams, probeBody; (function(_ = probeParams = function() { return x; }) { var x = 'inside'; probeBody = function() { return x; }; }()); console.log(probeParams(), probeBody())",
            "outside inside",
        ),
        (
            "a sloppy write to a function expression's name is ignored",
            "let ref = function BindingIdentifier() { eval('BindingIdentifier = 1'); return BindingIdentifier; }; console.log(ref() === ref)",
            "true",
        ),
        (
            "an eval's binding is deletable, and reading it then throws",
            "var initial = null, postDeletion; (function() { eval('initial = x; delete x; postDeletion = function() { x; }; var x;'); }()); var verdict; try { postDeletion(); verdict = 'no' } catch (e) { verdict = e instanceof ReferenceError ? 'threw' : 'other' } console.log(initial, verdict)",
            "undefined threw",
        ),
    ]);
}

#[test]
fn object_prototype_accessors_helpers_follow_the_annex() {
    check(&[
        (
            "defineGetter defines an enumerable configurable accessor",
            "var subject = {}; var get = function() { return 42; }; var r = subject.__defineGetter__('a', get); var d = Object.getOwnPropertyDescriptor(subject, 'a'); console.log(r, d.get === get, d.set, d.enumerable, d.configurable, subject.a)",
            "undefined true undefined true true 42",
        ),
        (
            "defineSetter keeps an existing getter, replaces the setter",
            "var subject = {}; var get = function() { return 'g'; }; var s1 = function() {}; var s2 = function() {}; subject.__defineGetter__('a', get); subject.__defineSetter__('a', s1); subject.__defineSetter__('a', s2); var d = Object.getOwnPropertyDescriptor(subject, 'a'); console.log(d.get === get, d.set === s2)",
            "true true",
        ),
        (
            "a data property becomes an accessor",
            "var subject = { a: 1 }; subject.__defineGetter__('a', function() { return 'now getter' }); console.log(subject.a, Object.getOwnPropertyDescriptor(subject, 'a').value)",
            "now getter undefined",
        ),
        (
            "a non-callable getter throws before the key is read",
            "var calls = 0; var key = { toString: function() { calls++ } }; var subject = {}; var threw = 'no'; try { subject.__defineGetter__(key, 1); } catch (e) { threw = e instanceof TypeError ? 'type' : 'other' } console.log(threw, calls)",
            "type 0",
        ),
        (
            "a throwing key conversion propagates",
            "var subject = {}; var key = { toString: function() { throw 7 } }; var caught = 'no'; try { subject.__defineGetter__(key, function() {}); } catch (e) { caught = e } console.log(caught)",
            "7",
        ),
        (
            "undefined and null receivers throw",
            "var f = Object.prototype.__defineGetter__; var out = []; for (var receiver of [undefined, null]) { try { f.call(receiver, 'a', function() {}); out.push('no') } catch (e) { out.push(e instanceof TypeError ? 'type' : 'other') } } var l = Object.prototype.__lookupGetter__; try { l.call(undefined, 'a'); out.push('no') } catch (e) { out.push(e instanceof TypeError ? 'type' : 'other') } console.log(out.join(' '))",
            "type type type",
        ),
        (
            "lookupGetter finds the getter half",
            "var get = function() {}; var root = Object.defineProperty({}, 'target', { get: get }); var subject = Object.create(root); console.log(subject.__lookupGetter__('target') === get, subject.__lookupSetter__('target'))",
            "true undefined",
        ),
        (
            "a data property stops the lookup",
            "var get = function() {}; var root = Object.defineProperty({}, 'target', { get: get }); var subject = Object.create(root, { target: { value: 1 } }); console.log(subject.__lookupGetter__('target'))",
            "undefined",
        ),
        (
            "lookupSetter walks the chain",
            "var set = function() {}; var subject = Object.create(Object.create(Object.prototype, { a: { set: set, configurable: true } })); console.log(subject.__lookupSetter__('a') === set, subject.__lookupGetter__('a'))",
            "true undefined",
        ),
        (
            "names and lengths",
            "console.log(Object.prototype.__defineGetter__.name, Object.prototype.__defineGetter__.length, Object.prototype.__lookupSetter__.name, Object.prototype.__lookupSetter__.length)",
            "__defineGetter__ 2 __lookupSetter__ 1",
        ),
    ]);
}

#[test]
fn svelte_scheduler_shape_compiles() {
    check(&[
        (
            "private field and method together",
            "class A { #x = 1; #get() { return this.#x; } run() { this.#x = 2; return this.#get(); } } console.log(new A().run())",
            "2",
        ),
        (
            "private method with hoisted vars in loops",
            r#"
var Batch = class Batch {
  #scheduled = [];
  #resolve() {
    var roots = [];
    for (const effect of this.#scheduled) {
      if ((effect.f & 16384) !== 0 || (effect.f & 6144) === 0) continue;
      var e = effect;
      var covered = false;
      while (e.parent !== null) {
        e = e.parent;
        var flags = e.f;
        if ((flags & 96) !== 0) {
          if ((flags & 1024) === 0) { covered = true; break; }
          e.f = 3;
        }
      }
      if (!covered) roots.push(e);
    }
    this.#scheduled = [];
    return roots;
  }
  run(list) { this.#scheduled = list; return this.#resolve().length; }
};
const b = new Batch();
console.log(b.run([{ f: 6144, parent: { parent: null, f: 1 } }]));
"#,
            "1",
        ),
        (
            "continue in a for-of keeps one block per iteration",
            r#"
function f(list) {
  var out = 0;
  for (const x of list) {
    if (x < 0) continue;
    var e = x;
    e += 1;
    out += e;
  }
  return out;
}
console.log(f([-1, 1, 2]), f([1, -1, 1]));
"#,
            "5 4",
        ),
    ]);
}

#[test]
fn css_escapes_identifiers_and_answers_supports_like_cssom() {
    check(&[
        (
            "escape",
            r##"console.log(JSON.stringify([CSS.escape("1a"), CSS.escape("-1a"), CSS.escape("-"), CSS.escape("--x"), CSS.escape("a b"), CSS.escape("#id.x"), CSS.escape("a\u0001"), CSS.escape("\0"), CSS.escape("é_9"), CSS.escape(5)]))"##,
            r##"["\\31 a","-\\31 a","\\-","--x","a\\ b","\\#id\\.x","a\\1 ","�","é_9","\\35 "]"##,
        ),
        (
            "supports",
            r#"console.log(CSS.supports("display", "grid"), CSS.supports("display: grid"), CSS.supports("(display: nonsense)"), CSS.supports("color", "red"))"#,
            "true true false true",
        ),
        (
            "missing argument",
            "try { CSS.escape(); } catch (error) { console.log(error instanceof TypeError); }",
            "true",
        ),
    ]);
}

#[test]
fn parameter_expressions_are_found_inside_patterns() {
    check(&[
        (
            "a default nested in an array pattern",
            "var x = 'outer'; function f([g = () => x]) { var x = 'inner'; return g(); } console.log(f([]))",
            "outer",
        ),
        (
            "a computed key in an object pattern",
            "var x = 'outer'; var probe; function f({ [(probe = () => x, 'k')]: v }) { var x = 'inner'; return probe(); } console.log(f({ k: 1 }))",
            "outer",
        ),
        (
            "a default nested in a rest pattern",
            "var x = 'outer'; function f(...[g = () => x]) { var x = 'inner'; return g(); } console.log(f())",
            "outer",
        ),
    ]);
}

#[test]
fn body_vars_start_with_the_parameter_they_share_a_name_with() {
    check(&[
        (
            "a default parameter",
            "function f(a = 0) { var a; return a; } console.log(f(1), f())",
            "1 0",
        ),
        (
            "a bare rest",
            "function f(a, ...r) { var a; return a; } console.log(f(1))",
            "1",
        ),
        (
            "a destructured parameter",
            "function f({ a }, b = 2) { var a, b; return a + b; } console.log(f({ a: 1 }))",
            "3",
        ),
        (
            "the arguments object",
            "function f(a = 0) { var arguments; return typeof arguments + arguments.length; } console.log(f(1, 2))",
            "object2",
        ),
        (
            "a body function wins",
            "function f(a = 0) { var a; function a() {} return typeof a; } console.log(f(1))",
            "function",
        ),
        (
            "the copy is not the parameter",
            "function f(a = 0, g = () => a) { var a; a = 5; return [a, g()].join(); } console.log(f(1))",
            "5,1",
        ),
    ]);
}

#[test]
fn a_function_expression_name_is_immutable() {
    check(&[
        (
            "a sloppy write is ignored",
            "console.log((function f() { f = 1; return typeof f; })())",
            "function",
        ),
        (
            "so are compound and destructuring writes",
            "console.log((function f() { f += 1; [f] = [2]; ({ f } = { f: 3 }); return typeof f; })())",
            "function",
        ),
        (
            "a strict write throws",
            "console.log((function f() { 'use strict'; try { f = 1; return 'no throw'; } catch (e) { return e instanceof TypeError; } })())",
            "true",
        ),
        (
            "a var of the same name is its own binding",
            "console.log((function f() { var f = 1; return f; })())",
            "1",
        ),
    ]);
}

#[test]
fn an_inferred_class_name_is_not_bound_inside_the_class() {
    check(&[(
        "the outer binding is read",
        "var A = class { static m() { return typeof A; } }; var B = A; A = 1; console.log(B.m(), B.name)",
        "number A",
    )]);
}

#[test]
fn direct_eval_keeps_the_callers_bindings_immutable() {
    check(&[
        (
            "a sloppy write to a const throws",
            "function f() { const c = 1; try { eval('c = 2'); return 'no throw ' + c; } catch (e) { return e instanceof TypeError; } } console.log(f())",
            "true",
        ),
        (
            "a strict one too",
            "function f() { 'use strict'; const c = 1; try { eval('c = 2'); return 'no throw'; } catch (e) { return e instanceof TypeError; } } console.log(f())",
            "true",
        ),
        (
            "a let still in its dead zone throws",
            "function f() { { try { eval('t'); return 'no throw'; } catch (e) { return e instanceof ReferenceError; } let t; } } console.log(f())",
            "true",
        ),
        (
            "a class's inner name",
            "class K { m() { try { eval('K = 1'); return 'no throw'; } catch (e) { return e instanceof TypeError; } } } console.log(new K().m())",
            "true",
        ),
        (
            "a strict write to a function expression's name throws",
            "console.log((function g() { 'use strict'; try { eval('g = 1'); return 'no throw'; } catch (e) { return e instanceof TypeError; } })())",
            "true",
        ),
        (
            "a let is still writable",
            "function f() { let l = 1; eval('l = 2'); return l; } console.log(f())",
            "2",
        ),
    ]);
}

#[test]
fn direct_eval_declares_only_what_its_variable_environment_lacks() {
    check(&[
        (
            "an outer binding of the name stays apart",
            "function o() { var x = 'o'; function f() { eval('var x = 1'); return x; } var inner = f(); return [inner, x].join(); } console.log(o())",
            "1,o",
        ),
        (
            "a strict closure sees the eval's var",
            "function o() { eval('var x = 1'); return (function () { 'use strict'; return x; })(); } console.log(o())",
            "1",
        ),
        (
            "a closure made before the eval sees it too",
            "function v() { var h = function () { return typeof late; }; eval('var late = 1'); return h(); } console.log(v())",
            "number",
        ),
    ]);
}

#[test]
fn direct_eval_sees_the_callers_this_and_function_state() {
    check(&[
        (
            "this in a method",
            "var obj = { m() { return eval('this'); } }; console.log(obj.m() === obj)",
            "true",
        ),
        (
            "this in a strict function",
            "function s() { 'use strict'; return eval('this'); } console.log(s())",
            "undefined",
        ),
        (
            "arguments",
            "function f() { return eval('arguments.length'); } console.log(f(1, 2, 3))",
            "3",
        ),
        (
            "new.target",
            "function F() { this.t = eval('new.target'); } console.log(new F().t === F)",
            "true",
        ),
        (
            "super property",
            "var base = { greet() { return 'hi'; } }; var o = { __proto__: base, m() { return eval('super.greet()'); } }; console.log(o.m())",
            "hi",
        ),
        (
            "an arrow's this",
            "var obj = { m() { return (() => eval('this'))(); } }; console.log(obj.m() === obj)",
            "true",
        ),
        (
            "an arrow's arguments",
            "function f() { return (() => eval('arguments[0]'))(); } console.log(f(7))",
            "7",
        ),
        (
            "an arrow made by the eval",
            "var obj = { m() { return eval('(() => this)()'); } }; console.log(obj.m() === obj)",
            "true",
        ),
        (
            "super() in a derived constructor",
            "class A { constructor() { this.a = 1; } } class B extends A { constructor() { eval('super()'); this.b = 2; } } var b = new B(); console.log(b.a, b.b, b instanceof B)",
            "1 2 true",
        ),
        (
            "new.target outside a function is refused",
            "try { eval('new.target'); console.log('no throw') } catch (e) { console.log(e instanceof SyntaxError) }",
            "true",
        ),
        (
            "super outside a method is refused",
            "function f() { try { eval('super.x'); return 'no throw'; } catch (e) { return e instanceof SyntaxError; } } console.log(f())",
            "true",
        ),
    ]);
}

#[test]
fn direct_eval_sees_block_catch_and_with_scopes() {
    check(&[
        (
            "a block's let",
            "{ let y = 5; console.log(eval('y')) }",
            "5",
        ),
        (
            "a catch parameter",
            "try { throw 1 } catch (e) { console.log(eval('e')) }",
            "1",
        ),
        (
            "a with object",
            "with ({ w: 3 }) { console.log(eval('w')) }",
            "3",
        ),
        (
            "a with object in a function",
            "function f() { with ({ w: 4 }) { return eval('w'); } } console.log(f())",
            "4",
        ),
        (
            "a var declared inside a with lands in the function",
            "function f() { var o = {}; with (o) { eval('var v = 2'); } return [typeof o.v, v].join(); } console.log(f())",
            "undefined,2",
        ),
        (
            "a with object nearer than an eval var wins",
            "function f() { eval('var w = 1'); with ({ w: 2 }) { return w; } } console.log(f())",
            "2",
        ),
        (
            "an eval var nearer than a with object wins",
            "var r; with ({ w: 2 }) { r = (function () { eval('var w = 1'); return w; })(); } console.log(r)",
            "1",
        ),
    ]);
}

#[test]
fn direct_eval_refuses_a_var_a_lexical_binding_already_holds() {
    check(&[
        (
            "a script's let",
            "let L = 1; try { eval('var L = 2'); console.log('no throw') } catch (e) { console.log(e instanceof SyntaxError, L) }",
            "true 1",
        ),
        (
            "a function body's let",
            "function w() { let L; { eval('var L = 2'); } } try { w(); console.log('no throw') } catch (e) { console.log(e instanceof SyntaxError) }",
            "true",
        ),
        (
            "a block's let",
            "function w() { { let L; eval('var L = 2'); } } try { w(); console.log('no throw') } catch (e) { console.log(e instanceof SyntaxError) }",
            "true",
        ),
        (
            "a function declaration too",
            "function w() { let F; { eval('function F() {}'); } } try { w(); console.log('no throw') } catch (e) { console.log(e instanceof SyntaxError) }",
            "true",
        ),
        (
            "nothing is declared when it refuses",
            "function w() { var r; { let L; try { eval('var ok, L'); } catch (e) {} } return typeof ok; } console.log(w())",
            "undefined",
        ),
        (
            "a catch parameter may share the name",
            "function c() { var r; try { throw 1 } catch (e) { eval('var e = 2'); r = e; } return r + ',' + typeof e; } console.log(c())",
            "2,undefined",
        ),
    ]);
}

#[test]
fn eval_is_direct_whenever_the_name_holds_the_intrinsic() {
    check(&[
        (
            "a local named eval",
            "function f() { var eval = globalThis.eval; var x = 'local'; return eval('x'); } console.log(f())",
            "local",
        ),
        (
            "spread arguments",
            "function f() { var x = 'spread'; return eval(...['x']); } console.log(f())",
            "spread",
        ),
        (
            "an eval found on a with object",
            "function f() { var x = 'with'; with ({ eval }) return eval('x'); } console.log(f())",
            "with",
        ),
        (
            "another function found on a with object is called with it",
            "var o = { eval: function () { return this === o; } }; with (o) console.log(eval('1'))",
            "true",
        ),
        (
            "a copy is still indirect",
            "function f() { var x = 'l'; var e = eval; return e('typeof x'); } console.log(f())",
            "undefined",
        ),
        (
            "an optional call is indirect",
            "function f() { var x = 'l'; return eval?.('typeof x'); } console.log(f())",
            "undefined",
        ),
    ]);
}

#[test]
fn a_deleted_eval_binding_stops_shadowing() {
    check(&[
        (
            "inside the eval",
            "var gx = 'g'; function v() { return eval('var gx = 1; delete gx; gx'); } console.log(v())",
            "g",
        ),
        (
            "from the caller",
            "var gy = 'g'; function v() { eval('var gy = 1'); var before = gy; var deleted = delete gy; return [before, deleted, gy].join(); } console.log(v())",
            "1,true,g",
        ),
        (
            "a declared var is not deletable",
            "function v() { var d = 1; return eval('delete d'); } console.log(v())",
            "false",
        ),
    ]);
}

#[test]
fn eval_declares_globals_by_the_global_objects_own_attributes() {
    check(&[
        (
            "a var may name an existing global",
            "eval('var NaN'); eval('var undefined'); console.log(typeof NaN, typeof undefined)",
            "number undefined",
        ),
        (
            "a function may replace a configurable global",
            "eval('function globalThis() { return 1; }'); console.log(typeof globalThis)",
            "function",
        ),
        (
            "the restricted globals are non-writable and non-configurable",
            "var d = Object.getOwnPropertyDescriptor(globalThis, 'NaN'); console.log(d.writable, d.enumerable, d.configurable, Number.isNaN(d.value))",
            "false false false true",
        ),
        (
            "a function may not replace a non-configurable accessor",
            "Object.defineProperty(globalThis, 'fixedFn', { get: function () { return 1; }, configurable: false }); try { eval('function fixedFn() {}'); console.log('no throw') } catch (e) { console.log(e instanceof TypeError, fixedFn) }",
            "true 1",
        ),
        (
            "a var may still name it",
            "Object.defineProperty(globalThis, 'fixedVar', { get: function () { return 2; }, configurable: false }); eval('var fixedVar'); console.log(fixedVar)",
            "2",
        ),
        (
            "deleting a restricted global fails",
            "console.log(delete NaN, delete globalThis.Infinity, typeof NaN, typeof Infinity)",
            "false false number number",
        ),
        (
            "a function with an eval call still reads the globals",
            "function f() { eval(''); return [undefined, NaN, typeof missing, typeof Infinity].join(); } console.log(f())",
            ",NaN,undefined,number",
        ),
        (
            "nothing is declared when one function is refused",
            "try { eval('var early; function NaN() {}'); } catch (e) {} console.log(typeof early)",
            "undefined",
        ),
    ]);
}

#[test]
fn a_scope_past_the_slot_limit_is_refused() {
    let declarations = "var parts = ['function big() {']; for (var i = 0; i < 70000; i++) parts.push('var v' + i + ';'); parts.push('return v69999; }'); var s = parts.join('');";
    check(&[
        (
            "a function's vars",
            &format!(
                "{declarations} try {{ eval(s); console.log('no throw') }} catch (e) {{ console.log(e instanceof SyntaxError) }}"
            ),
            "true",
        ),
        (
            "an eval growing its caller",
            "var parts = []; for (var i = 0; i < 70000; i++) parts.push('var w' + i + ';'); var s = parts.join(''); function g() { eval(s); return typeof w0; } try { g(); console.log('no throw') } catch (e) { console.log(e instanceof SyntaxError) }",
            "true",
        ),
        (
            "a function's blocks",
            "var parts = ['function blocks() {']; for (var i = 0; i < 70000; i++) parts.push('{ let b; }'); parts.push('}'); var s = parts.join(''); try { eval(s); console.log('no throw') } catch (e) { console.log(e instanceof SyntaxError) }",
            "true",
        ),
        (
            "one block's lets",
            "var parts = ['{']; for (var i = 0; i < 70000; i++) parts.push('let b' + i + ';'); parts.push('}'); var s = parts.join(''); try { eval(s); console.log('no throw') } catch (e) { console.log(e instanceof SyntaxError) }",
            "true",
        ),
        (
            "a body's variable environment",
            "var parts = ['function f(a = 0) {']; for (var i = 0; i < 70000; i++) parts.push('var v' + i + ';'); parts.push('}'); var s = parts.join(''); try { eval(s); console.log('no throw') } catch (e) { console.log(e instanceof SyntaxError) }",
            "true",
        ),
        (
            "a strict eval's vars",
            "var parts = ['\"use strict\";']; for (var i = 0; i < 70000; i++) parts.push('var v' + i + ';'); var s = parts.join(''); try { eval(s); console.log('no throw') } catch (e) { console.log(e instanceof SyntaxError) }",
            "true",
        ),
    ]);
}

#[test]
fn deep_native_reentry_throws_instead_of_overflowing() {
    let cases = [
        "function r() { eval('r()'); } try { r(); } catch (e) { console.log(e instanceof RangeError); }",
        "function r() { [1].map(r); } try { r(); } catch (e) { console.log(e instanceof RangeError); }",
        "function r() { r.call(null); } try { r(); } catch (e) { console.log(e instanceof RangeError); }",
        "var o = { get x() { return this.x; } }; try { o.x; } catch (e) { console.log(e instanceof RangeError); }",
    ];
    for source in cases {
        let output = std::thread::Builder::new()
            .stack_size(1 << 20)
            .spawn(move || run(source))
            .expect("thread")
            .join()
            .expect("no overflow");
        assert_eq!(output, Ok("true".to_string()), "{source}");
    }
}

#[test]
fn sloppy_blocks_may_repeat_a_function_declaration() {
    check(&[
        (
            "the later declaration wins",
            "{ function d() { return 1; } function d() { return 2; } console.log(d()) }",
            "2",
        ),
        (
            "a switch's clauses too",
            "switch (1) { case 1: function d() { return 'a'; } default: function d() { return 'b'; } console.log(d()) }",
            "b",
        ),
        (
            "strict blocks still refuse",
            "try { eval('\"use strict\"; { function d() {} function d() {} }'); console.log('no throw') } catch (e) { console.log('threw', e instanceof SyntaxError) }",
            "threw true",
        ),
        (
            "a generator is not exempt",
            "try { eval('{ function d() {} function* d() {} }'); console.log('no throw') } catch (e) { console.log('threw', e instanceof SyntaxError) }",
            "threw true",
        ),
        (
            "a let is not exempt",
            "try { eval('{ function d() {} let d; }'); console.log('no throw') } catch (e) { console.log('threw', e instanceof SyntaxError) }",
            "threw true",
        ),
    ]);
}

#[test]
fn lookup_accessor_helpers_ask_a_proxy_for_its_prototype() {
    check(&[(
        "getPrototypeOf trap",
        "var get = function () {}; var set = function () {}; var proto = Object.defineProperty({}, 'x', { get: get, set: set }); var seen = 0; var p = new Proxy({}, { getPrototypeOf: function () { seen++; return proto; } }); console.log(p.__lookupGetter__('x') === get, p.__lookupSetter__('x') === set, seen)",
        "true true 2",
    )]);
}

#[test]
fn array_callbacks_see_the_wrapper_the_length_came_from() {
    check(&[(
        "one coercion",
        "var from; Object.defineProperty(Number.prototype, 'length', { get: function () { from = this; return 1; }, configurable: true }); Number.prototype[0] = 'v'; var seen; Array.prototype.forEach.call(5, function (v, i, o) { seen = o; }); console.log(seen === from, typeof seen)",
        "true object",
    )]);
}

#[test]
fn canvas_smoothing_samples_like_chromium() {
    // seeded noise, then pixels chromium drew from it in edge 157 (cpu raster) at each setting
    let setup = r#"
        const W = 64, H = 48;
        const source = document.createElement("canvas");
        source.width = W; source.height = H;
        const sctx = source.getContext("2d");
        let seed = 12345;
        const next = () => (seed = (seed * 1103515245 + 12345) >>> 0) >>> 24;
        for (let i = 0; i < W * H; i++) {
            sctx.fillStyle = "rgb(" + next() + "," + next() + "," + next() + ")";
            sctx.fillRect(i % W, Math.floor(i / W), 1, 1);
        }
        const draw = (quality, dw, dh, picks) => {
            const canvas = document.createElement("canvas");
            canvas.width = dw; canvas.height = dh;
            const ctx = canvas.getContext("2d", { willReadFrequently: true });
            if (quality === "off") ctx.imageSmoothingEnabled = false; else ctx.imageSmoothingQuality = quality;
            ctx.drawImage(source, 0, 0, W, H, 0, 0, dw, dh);
            const data = ctx.getImageData(0, 0, dw, dh).data;
            return picks.map(([x, y]) => [0, 1, 2].map((c) => data[(y * dw + x) * 4 + c]));
        };
        const near = (got, want, slack) => got.every((pixel, i) => pixel.every((v, c) => Math.abs(v - want[i][c]) <= slack));
    "#;
    check(&[
        (
            "settings",
            &format!(
                "{setup} const c = document.createElement('canvas').getContext('2d'); const before = c.imageSmoothingEnabled + ' ' + c.imageSmoothingQuality; c.imageSmoothingQuality = 'high'; c.imageSmoothingQuality = 'best'; c.imageSmoothingEnabled = 0; console.log(before, c.imageSmoothingEnabled, c.imageSmoothingQuality)"
            ),
            "true low false high",
        ),
        (
            "nearest and low are exact",
            &format!(
                "{setup} const picks = [[3, 2], [10, 7], [17, 12]]; console.log(near(draw('off', 21, 16, picks), [[111, 67, 1], [27, 105, 0], [135, 63, 77]], 0), near(draw('low', 21, 16, picks), [[105, 75, 6], [16, 60, 65], [142, 70, 72]], 0))"
            ),
            "true true",
        ),
        (
            "high mipmaps down and medium and high differ up",
            &format!(
                "{setup} const picks = [[40, 30], [77, 51]]; console.log(near(draw('high', 21, 16, [[3, 2], [10, 7], [17, 12]]), [[112, 114, 98], [89, 139, 83], [172, 144, 108]], 2), near(draw('high', 128, 96, picks), [[118, 59, 18], [93, 99, 188]], 1), near(draw('medium', 128, 96, picks), [[119, 63, 30], [95, 101, 185]], 1))"
            ),
            "true true true",
        ),
    ]);
}

#[cfg(feature = "media")]
#[test]
fn documents_import_and_adopt_nodes() {
    check(&[
        (
            "import a template's content deep, as svelte does for a video",
            r#"const t = document.createElement("template"); t.innerHTML = "<video muted></video><b>x</b>"; const copy = document.importNode(t.content, true); console.log(copy.childNodes.length, copy.firstChild.nodeName, copy.firstChild.muted, t.content.childNodes.length, document.importNode(t.content).childNodes.length)"#,
            "2 VIDEO true 2 0",
        ),
        (
            "adopt takes a node out of its parent",
            r#"const p = document.getElementById("status"); const s = document.createElement("span"); p.append(s); const back = document.adoptNode(s); console.log(back === s, s.parentNode, p.childNodes.length)"#,
            "true null 0",
        ),
        (
            "a document can be neither imported nor adopted",
            r#"for (const f of ["importNode", "adoptNode"]) { try { document[f](document); } catch (e) { console.log(e.name); } } try { document.importNode(5); } catch (e) { console.log(e instanceof TypeError); }"#,
            "NotSupportedError\nNotSupportedError\ntrue",
        ),
    ]);
}

#[test]
fn importing_a_node_upgrades_the_custom_elements_in_the_copy() {
    check(&[
        (
            "a property set right after the import reaches the element's setter",
            r#"class Label extends HTMLElement { constructor() { super(); this.seen = []; } set data(value) { this.seen.push(value); } }
            const t = document.createElement("template"); t.innerHTML = "<div><x-label></x-label></div>";
            customElements.define("x-label", Label);
            const label = document.importNode(t.content, true).querySelector("x-label");
            label.data = "text";
            console.log(label instanceof Label, Object.hasOwn(label, "data"), label.seen.join());
            console.log(t.content.querySelector("x-label") instanceof Label);"#,
            "true false text\nfalse",
        ),
        (
            "upgrades run in tree order over the finished copy, once, and connect on insertion",
            r#"const log = []; class Part extends HTMLElement { static observedAttributes = ["id"];
                constructor() { super(); log.push("new " + this.id + " " + this.childNodes.length); }
                attributeChangedCallback(name, old, value) { log.push(name + " " + old + " " + value); }
                connectedCallback() { log.push("connected " + this.id); } }
            const t = document.createElement("template"); t.innerHTML = `<x-part id="a"><x-part id="b"></x-part></x-part><x-part id="c"></x-part>`;
            customElements.define("x-part", Part);
            const copy = document.importNode(t.content, true); log.push("imported");
            document.getElementById("status").append(copy); console.log(log.join());"#,
            "new a 1,id null a,new b 0,id null b,new c 0,id null c,imported,connected a,connected b,connected c",
        ),
        (
            "a shallow import, a borrowed method and a template nested in the copy",
            r#"class Item extends HTMLElement {}
            const t = document.createElement("template"); t.innerHTML = "<x-item><x-item></x-item></x-item><template><x-item></x-item></template>";
            customElements.define("x-item", Item);
            const { importNode } = document;
            const shallow = importNode.call(document, t.content.firstChild);
            const nested = document.importNode(t.content, true).lastChild.content.firstChild;
            console.log(shallow instanceof Item, shallow.childNodes.length, nested instanceof Item);"#,
            "true 0 false",
        ),
        (
            "a constructor that throws is reported and leaves the rest of the copy to upgrade",
            r#"class Bad extends HTMLElement { constructor() { super(); throw new Error("bad"); } } class Good extends HTMLElement {}
            addEventListener("error", (event) => { event.preventDefault(); console.log(event.message.includes("bad")); });
            const t = document.createElement("template"); t.innerHTML = "<x-bad></x-bad><x-good></x-good>";
            customElements.define("x-bad", Bad); customElements.define("x-good", Good);
            const copy = document.importNode(t.content, true); console.log(copy.childNodes.length, copy.lastChild instanceof Good);"#,
            "true\n2 true",
        ),
    ]);
}

#[test]
fn browser_objects_take_properties_a_page_adds() {
    check(&[
        (
            "a property is written, listed, defined and deleted",
            r#"const p = document.getElementById("status"), mark = Symbol("mark"), out = [];
            for (const object of [location, history, navigator, crypto, crypto.subtle, p.style, p.classList]) {
                const seen = [];
                object.mine = 1; object[mark] = 2;
                seen.push(object.mine, object[mark], Object.hasOwn(object, "mine"), "mine" in object, Object.keys(object).includes("mine"), Object.getOwnPropertySymbols(object).length);
                Object.defineProperty(object, "fixed", { value: 3, configurable: true });
                try { (() => { "use strict"; object.fixed = 4; })(); } catch (error) { seen.push(error.name); }
                let held = 5;
                Object.defineProperty(object, "held", { get() { return this === object && held; }, set(value) { held = value; }, configurable: true });
                object.held = 6;
                seen.push(object.fixed, object.held, delete object.mine, object.mine, delete object.held, "held" in object);
                out.push(seen.join());
            }
            console.log(new Set(out).size, out[0]);"#,
            "1 1,2,true,true,true,1,TypeError,3,6,true,,true,false",
        ),
        (
            "a definition covers the browser's own member",
            r#"Object.defineProperty(navigator, "language", { get: () => "xx", configurable: true });
            const push = history.pushState; let calls = 0;
            history.pushState = function (...given) { calls++; return push.apply(this, given); };
            history.pushState(null, '', '#a');
            const before = Object.getOwnPropertyDescriptor(History.prototype, "scrollRestoration");
            Object.defineProperty(history, "scrollRestoration", { get() { return before.get.call(this) + "!"; }, set(value) { before.set.call(this, value); }, configurable: true });
            history.scrollRestoration = "manual";
            console.log(navigator.language, delete navigator.language, navigator.language !== "xx", calls, history.scrollRestoration);"#,
            "xx true true 1 manual!",
        ),
        (
            "a method replaced on the prototype is the one that runs",
            r#"const out = [];
            for (const [object, name] of [[history, "back"], [crypto, "randomUUID"], [localStorage, "getItem"], [navigator, "sendBeacon"]]) {
                const proto = Object.getPrototypeOf(object), native = proto[name];
                out.push(object[name] === native);
                proto[name] = () => "mine"; out.push(object[name]()); proto[name] = native;
            }
            console.log(out.join());"#,
            "true,mine,true,mine,true,mine,true,mine",
        ),
        (
            "a name defined on storage or a dataset is an item",
            r#"const p = document.getElementById("status");
            Object.defineProperty(localStorage, "a", { value: 1 }); Object.defineProperty(p.dataset, "aB", { value: 2 });
            console.log(localStorage.getItem("a"), p.getAttribute("data-a-b"), Object.keys(localStorage).join());
            p.style.width = "5px"; p.style.nothing = 1; p.style.length = 9;
            console.log(p.getAttribute("style"), p.style.nothing, p.style.length, p.cloneNode().style.nothing);
            console.log("aB" in p.dataset, "b" in p.dataset, delete p.dataset.aB, p.hasAttribute("data-a-b"), p.dataset.b, delete localStorage.a, localStorage.length);
            console.log([p.classList, p.dataset, console, new TextEncoder(), new TextDecoder()].map((object) => Object.prototype.toString.call(object).slice(8, -1)).join());"#,
            "1 2 a\nwidth: 5px; 1 1 undefined\ntrue false true false undefined true 0\nDOMTokenList,DOMStringMap,console,TextEncoder,TextDecoder",
        ),
    ]);
}

#[test]
fn with_proxy_and_binding_resolution_follow_the_specification() {
    check(&[
        (
            "strict with read throws when deleted during unscopables lookup",
            r#"
            const obj = {
              x: 1,
              get [Symbol.unscopables]() {
                delete obj.x;
                return {};
              }
            };
            const fn = Function("obj", "with (obj) { return (function () { 'use strict'; return x; })(); }");
            try {
              fn(obj);
              console.log("no throw");
            } catch (e) {
              console.log(e instanceof ReferenceError);
            }
            "#,
            "true",
        ),
        (
            "with proxy get binding checks has twice before reading",
            r#"
            const log = [];
            const target = { x: 42 };
            const proxy = new Proxy(target, {
              has(t, k) { log.push("has:" + String(k)); return k in t; },
              get(t, k, r) { log.push("get:" + String(k)); return Reflect.get(t, k, r); }
            });
            function read() { with (proxy) { return x; } }
            console.log(read());
            console.log(log.join(","));
            "#,
            "42\nhas:x,get:Symbol(Symbol.unscopables),has:x,get:x",
        ),
        (
            "var inside with resolves binding before evaluating initializer",
            r#"
            var x = "outer";
            const env = { x: "inner" };
            with (env) {
              var x = (delete env.x, "value");
            }
            console.log(env.x, x);
            "#,
            "value outer",
        ),
    ]);
}

#[test]
fn eval_super_primitive_and_global_descriptors_follow_the_specification() {
    check(&[
        (
            "indirect eval creates configurable global var and function bindings",
            r#"
            (0, eval)("var indirectVar = 1; function indirectFn() { return 2; }");
            const d1 = Object.getOwnPropertyDescriptor(globalThis, "indirectVar");
            const d2 = Object.getOwnPropertyDescriptor(globalThis, "indirectFn");
            console.log(d1.configurable, d2.configurable, delete globalThis.indirectVar, delete globalThis.indirectFn);
            "#,
            "true true true true",
        ),
        (
            "super property assignment evaluates rhs before throwing on null home prototype",
            r#"
            const log = [];
            const obj = {
              __proto__: null,
              run() {
                super.x = (log.push("rhs"), 7);
              }
            };
            try {
              obj.run();
            } catch (e) {
              console.log(e instanceof TypeError, log.join(","));
            }
            "#,
            "true rhs",
        ),
        (
            "primitive set walks prototype proxy",
            r#"
            let seen = "";
            const p = new Proxy({}, {
              set(t, k, v, r) {
                seen = String(k) + ":" + v + ":" + typeof r;
                return true;
              }
            });
            Object.setPrototypeOf(Number.prototype, p);
            try {
              (1).missingProp = 9;
              console.log(seen);
            } finally {
              Object.setPrototypeOf(Number.prototype, Object.prototype);
            }
            "#,
            "missingProp:9:number",
        ),
        (
            "defineProperties merges existing global property descriptors",
            r#"
            Object.defineProperty(globalThis, "gDescTest", { value: 1, writable: true, enumerable: true, configurable: true });
            Object.defineProperties(globalThis, { gDescTest: { enumerable: false } });
            const d = Object.getOwnPropertyDescriptor(globalThis, "gDescTest");
            console.log(d.value, d.writable, d.enumerable, d.configurable);
            delete globalThis.gDescTest;
            "#,
            "1 true false true",
        ),
        (
            "proxy set on array preserves receiver on prototype setter",
            r#"
            let gotReceiver = false;
            const arr = [];
            const proto = { set tag(v) { gotReceiver = (this === proxy); } };
            Object.setPrototypeOf(arr, proto);
            const proxy = new Proxy(arr, {});
            proxy.tag = 1;
            console.log(gotReceiver);
            "#,
            "true",
        ),
    ]);
}

#[test]
fn using_destructuring_and_completion_values_follow_the_specification() {
    check(&[
        (
            "using preserves eval completion value and skips empty async disposal tick",
            r#"
            const v = eval("1; { using x = null; 2; }");
            const ticks = [];
            (async () => {
              {
                if (true) { ticks.push("before-skip"); } else { await using unused = null; }
              }
              ticks.push("after-empty");
              { await using empty = undefined; }
              ticks.push("after-await-nullish");
            })();
            Promise.resolve().then(() => ticks.push("microtask"));
            setTimeout(() => console.log(v, ticks.join(",")), 0);
            "#,
            "2 before-skip,after-empty,microtask,after-await-nullish",
        ),
        (
            "try finally break preserves completion value",
            r#"
            console.log(eval("1; L: try { 2; break L; } finally { 3; }"));
            console.log(eval("1; L: try { 2; } finally { break L; }"));
            "#,
            "2\nundefined",
        ),
        (
            "destructuring evaluates target reference before reading source",
            r#"
            const log = [];
            const target = {};
            const source = { get a() { log.push("get-a"); return 1; } };
            ({ a: target[(log.push("key-obj"), "k")] } = source);
            const iter = {
              [Symbol.iterator]() { return this; },
              next() { log.push("next"); return { value: 2, done: false }; },
              return() { log.push("close"); return { done: true }; }
            };
            [target[(log.push("key-arr"), "m")]] = iter;
            console.log(target.k, target.m, log.join(","));
            "#,
            "1 2 key-obj,get-a,key-arr,next,close",
        ),
        (
            "for-in array element assignment invokes Array.prototype setter",
            r#"
            let called = "";
            Object.defineProperty(Array.prototype, "0", {
              set(v) { called = v; },
              configurable: true,
            });
            try {
              const out = [];
              for (out[0] in { first: 1 }) {}
              console.log(called, out.length);
            } finally {
              delete Array.prototype[0];
            }
            "#,
            "first 0",
        ),
    ]);
}

#[test]
fn regexp_surrogates_and_unicode_properties_follow_the_specification() {
    check(&[
        (
            "non-unicode astral surrogate patterns and classes compile and match",
            r#"
            console.log(/𠮷/.test("𠮷"), /[𠮷]/.test("𠮷"), /[𠮷]/u.test("𠮷"));
            "#,
            "true true true",
        ),
        (
            "unicode script han property works under u and v flags",
            r#"
            console.log(/\p{Script=Han}/u.test("漢"), /\p{sc=Han}/v.test("字"), /\p{scx=Han}/v.test("a"));
            "#,
            "true true false",
        ),
    ]);
}

#[test]
fn async_generators_and_for_await_of_follow_the_specification() {
    check(&[
        (
            "async generator return unwraps thenables and implicit return skips extra tick",
            r#"
            const log = [];
            async function* gen() {
              yield 1;
            }
            (async () => {
              const g = gen();
              log.push((await g.next()).value);
              const res = await g.return({ then(resolve) { log.push("then"); resolve(99); } });
              log.push(res.done, res.value);
              console.log(log.join(","));
            })();
            "#,
            "1,then,true,99",
        ),
        (
            "for-await-of closes sync iterator on async generator destructuring return",
            r#"
            let closed = 0;
            const iter = {
              [Symbol.iterator]() { return this; },
              next() { return { value: 1, done: false }; },
              return() { closed++; return { done: true }; }
            };
            async function* ag([x]) {
              yield x;
            }
            (async () => {
              const g = ag(iter);
              await g.return("stop");
              console.log(closed);
            })();
            "#,
            "1",
        ),
        (
            "detached array buffer rejects dataview and typedarray access",
            r#"
            const ab = new ArrayBuffer(8);
            const dv = new DataView(ab);
            const ta = new Uint8Array(ab);
            const moved = ab.transfer(0);
            let dvThrew = false;
            try { dv.getUint8(0); } catch (e) { dvThrew = e instanceof TypeError; }
            console.log(ab.detached, ab.byteLength, ta.length, moved.byteLength, dvThrew);
            "#,
            "true 0 0 0 true",
        ),
    ]);
}

#[test]
fn module_namespace_exotic_operations_follow_the_specification() {
    let document = Document::parse("<p id='status'></p>").expect("document");
    let mut bundle = ResourceBundle::default();
    let origin = AppUrl::parse(&format!("{APP_ORIGIN}/entry.mjs")).expect("entry url");
    bundle
        .insert(
            "/mod.mjs",
            "application/javascript",
            b"export const x = 1; export let y = 2;".to_vec(),
        )
        .expect("insert module");
    let mut runtime =
        ScriptRuntime::with_resources(Rc::new(RefCell::new(document)), bundle, origin);
    runtime
        .execute(
            r#"
            (async () => {
              const ns = await import("./mod.mjs", { with: {} });
              const setOk = Reflect.set(ns, "x", 9);
              const sameOk = Reflect.defineProperty(ns, "x", { value: 1, writable: true, enumerable: true, configurable: false });
              const diffOk = Reflect.defineProperty(ns, "x", { value: 9 });
              const symOk = Reflect.defineProperty(ns, Symbol.toStringTag, { value: "Module" });
              let srcErr = "";
              try { await import.source("./mod.mjs"); } catch (e) { srcErr = e.name; }
              console.log(ns.x, ns.y, setOk, sameOk, diffOk, symOk, srcErr);
            })();
            "#,
        )
        .expect("dynamic import executes");
    runtime.advance_time(1000).expect("microtasks drain");
    assert_eq!(
        runtime.logs().join("\n"),
        "1 2 false true false true SyntaxError"
    );
}

#[test]
fn iterator_helpers_chain_deeply_without_stack_overflow() {
    // runs on a 1 MiB stack to guard against debug stack-frame blowups in vm and call_native
    let handle = std::thread::Builder::new()
        .stack_size(1024 * 1024)
        .spawn(|| {
            let output = run(r#"
                let iter = [1, 2, 3, 4, 5, 6].values();
                for (let i = 0; i < 8; i++) {
                  iter = iter.map((x) => x + 1).filter((x) => x > 0);
                }
                console.log(iter.take(3).toArray().join(","));
            "#)
            .expect("deep iterator helper chain should succeed");
            assert_eq!(output, "9,10,11");
        })
        .expect("spawn test thread");
    handle
        .join()
        .expect("thread finished without stack overflow");
}

#[test]
fn multi_realm_intrinsics_species_and_eval_follow_the_specification() {
    let document = Document::parse("<p id='status'></p>").expect("document");
    let mut runtime = ScriptRuntime::new(Rc::new(RefCell::new(document)));
    runtime.install_test262_host();
    runtime
        .execute(
            r#"
            const other = $262.createRealm();
            const oGlobal = other.global;
            const oArr = oGlobal.Array.from([1, 2, 3]);
            const mapped = oArr.map((x) => x * 2);
            const sliced = oArr.slice(1);
            const constructed = Reflect.construct(Array, [], oGlobal.Object);
            const oMap = new oGlobal.Map([["k", 1]]);
            const oRe = new oGlobal.RegExp("ab");
            const oTa = new oGlobal.Uint8Array(2);
            const oErr = new oGlobal.TypeError("boom");

            const sloppyThis = oGlobal.eval("(function () { return this; })()") === oGlobal;
            const boxedProto =
              Object.getPrototypeOf(oGlobal.eval("(function () { return this; }).call(7)")) ===
              oGlobal.Number.prototype;
            oGlobal.eval("var crossVar = 42;");

            class DerivedBadRet extends oGlobal.Object {
              constructor() {
                return 5;
              }
            }
            let badRetRealm = false;
            try {
              new DerivedBadRet();
            } catch (e) {
              badRetRealm = e instanceof TypeError && !(e instanceof oGlobal.TypeError);
            }

            class DerivedUninit extends oGlobal.Object {
              constructor() {}
            }
            let uninitRealm = false;
            try {
              new DerivedUninit();
            } catch (e) {
              uninitRealm = e instanceof ReferenceError && !(e instanceof oGlobal.ReferenceError);
            }

            let nonCtorRealm = false;
            try {
              new (oGlobal.eval("() => {}"))();
            } catch (e) {
              nonCtorRealm = e instanceof TypeError && !(e instanceof oGlobal.TypeError);
            }

            const frozen = Object.defineProperty({}, "x", {
              value: 1,
              writable: false,
              configurable: false,
            });
            const p = new oGlobal.Proxy(frozen, {
              set() {
                return true;
              },
            });
            let proxyInvariantThrew = false;
            try {
              p.x = 2;
            } catch (e) {
              proxyInvariantThrew = e instanceof TypeError && !(e instanceof oGlobal.TypeError);
            }
            oGlobal.testProxy = p;
            const otherProxyInvariantThrew = oGlobal.eval(
              "(() => { try { testProxy.x = 2; return false; } catch (e) { return e instanceof TypeError; } })()"
            );

            console.log(
              mapped instanceof oGlobal.Array,
              sliced instanceof oGlobal.Array,
              Object.getPrototypeOf(constructed) === oGlobal.Object.prototype,
              oMap instanceof oGlobal.Map,
              oRe instanceof oGlobal.RegExp,
              oTa instanceof oGlobal.Uint8Array,
              oErr instanceof oGlobal.TypeError,
              sloppyThis,
              boxedProto,
              oGlobal.crossVar,
              badRetRealm,
              uninitRealm,
              nonCtorRealm,
              proxyInvariantThrew && otherProxyInvariantThrew
            );
            "#,
        )
        .expect("multi-realm script executes");
    assert_eq!(
        runtime.logs().join("\n"),
        "true true true true true true true true true 42 true true true true"
    );
}

#[test]
fn global_declaration_instantiation_and_script_eval_follow_the_specification() {
    let document = Document::parse("<p id='status'></p>").expect("document");
    let mut runtime = ScriptRuntime::new(Rc::new(RefCell::new(document)));
    runtime.install_test262_host();
    runtime
        .execute(
            r#"
            $262.evalScript("let lexA = 1; var varB = 2;");
            let dupLex = false;
            try {
              $262.evalScript("let lexA = 2;");
            } catch (e) {
              dupLex = e instanceof SyntaxError;
            }
            let varOverLex = false;
            try {
              $262.evalScript("var lexA = 3;");
            } catch (e) {
              varOverLex = e instanceof SyntaxError;
            }
            let restrictedLex = false;
            try {
              $262.evalScript("let NaN = 1;");
            } catch (e) {
              restrictedLex = e instanceof SyntaxError;
            }
            let strictDeleteThrew = false;
            try {
              (function () {
                "use strict";
                delete globalThis.NaN;
              })();
            } catch (e) {
              strictDeleteThrew = e instanceof TypeError;
            }
            Object.preventExtensions(globalThis);
            let nonExtVar = false;
            try {
              $262.evalScript("var brandNewGlobal = 1;");
            } catch (e) {
              nonExtVar = e instanceof TypeError;
            }
            $262.evalScript("var varB = 9;");
            console.log(
              lexA,
              varB,
              dupLex,
              varOverLex,
              restrictedLex,
              strictDeleteThrew,
              Object.isExtensible(globalThis),
              nonExtVar
            );
            "#,
        )
        .expect("global declaration instantiation script executes");
    assert_eq!(
        runtime.logs().join("\n"),
        "1 9 true true true true false true"
    );
}

#[test]
fn modules_promises_unicode_and_jit_tail_calls_follow_the_specification() {
    let document = Document::parse("<p id='status'></p>").expect("document");
    let mut bundle = ResourceBundle::default();
    let origin = AppUrl::parse(&format!("{APP_ORIGIN}/entry.mjs")).expect("entry url");
    bundle
        .insert(
            "/a.mjs",
            "application/javascript",
            b"export const x = 1;".to_vec(),
        )
        .expect("insert a");
    bundle
        .insert(
            "/b.mjs",
            "application/javascript",
            b"export const x = 2;".to_vec(),
        )
        .expect("insert b");
    bundle
        .insert(
            "/ambig.mjs",
            "application/javascript",
            b"export * from './a.mjs'; export * from './b.mjs';".to_vec(),
        )
        .expect("insert ambig");
    bundle
        .insert(
            "/use_ambig.mjs",
            "application/javascript",
            b"import { x } from './ambig.mjs'; export const out = x;".to_vec(),
        )
        .expect("insert use_ambig");
    bundle
        .insert("/note.txt", "text/plain", b"hello text".to_vec())
        .expect("insert note");
    let mut runtime =
        ScriptRuntime::with_resources(Rc::new(RefCell::new(document)), bundle, origin);
    runtime
        .execute(
            r#"
            (async () => {
              const ns1 = await import("./a.mjs");
              const ns2 = await import("./a.mjs");
              const txt = await import("./note.txt", { with: { type: "text" } });
              let ambigErr = "";
              try {
                await import("./use_ambig.mjs");
              } catch (e) {
                ambigErr = e.name;
              }

              // verify empty .then reaction schedules a microtask rather than settling synchronously
              const order = [];
              const p = Promise.resolve("v").then();
              p.then(() => order.push("after-empty"));
              Promise.resolve().then(() => order.push("tick1"));
              await p;
              await Promise.resolve();

              const nfcEq = "e\u0301".localeCompare("\u00e9") === 0;
              const cf1 = /\u0390/iu.test("\u1fd3");
              const cf2 = /\u03b0/iu.test("\u1fe3");
              const cf3 = /\ufb05/iu.test("\ufb06");

              function countdown(n, acc) {
                "use strict";
                if (n === 0) return acc;
                return countdown(n - 1, acc + 1);
              }
              const tailSum = countdown(20000, 0);

              function sliceTail(s, a, b) {
                "use strict";
                return s.slice(a, b);
              }
              function subAndFind(s) {
                "use strict";
                return (
                  s.substring(4, 1) +
                  ":" +
                  s.slice(-2) +
                  ":" +
                  s.startsWith("he") +
                  ":" +
                  s.endsWith("lo") +
                  ":" +
                  s.indexOf("ll") +
                  ":" +
                  s.charCodeAt(1) +
                  ":" +
                  Number.isNaN(s.charCodeAt(99))
                );
              }
              let strRes = "";
              for (let i = 0; i < 40; i++) {
                strRes = sliceTail("hello", 1, -1) + "|" + subAndFind("hello");
              }

              // verify for-in shape cache invalidates when a key is deleted mid-loop
              function runForIn(o) {
                const seen = [];
                for (const k in o) {
                  seen.push(k);
                  if (k === "a") delete o.b;
                }
                return seen.join(",");
              }
              let forInOut = "";
              for (let i = 0; i < 40; i++) {
                forInOut = runForIn({ a: 1, b: 2, c: 3 });
              }

              function checkIn(k, o) {
                return k in o;
              }
              const proto = { inherited: 1 };
              const child = Object.create(proto);
              child.own = 2;
              let inOk = true;
              for (let i = 0; i < 40; i++) {
                if (!checkIn("own", child) || !checkIn("inherited", child) || checkIn("nope", child)) {
                  inOk = false;
                }
              }

              // verify jit fast_call == 3 (non-simple params), slow tail calls, and gopd leaf
              function nonSimple(a = 10, { b = 2 } = {}, ...rest) {
                return a + b + rest.length;
              }
              function tailNonSimple(x) {
                return nonSimple(x, { b: 3 }, 1, 2);
              }
              function tailKeys(o) {
                return Object.keys(o);
              }
              function tailFnCall(fn, x) {
                return fn.call(null, x, undefined, 9);
              }
              const gopd = Object.getOwnPropertyDescriptor;
              const descObj = {
                v: 7,
                get g() {
                  return 9;
                },
              };
              let r2Ok = true;
              for (let i = 0; i < 50; i++) {
                if (nonSimple() !== 12 || nonSimple(5, { b: 4 }, 1) !== 10 || tailNonSimple(1) !== 6) {
                  r2Ok = false;
                }
                if (tailKeys(child).join(",") !== "own" || tailFnCall(nonSimple, 3) !== 6) {
                  r2Ok = false;
                }
                const d1 = Object.getOwnPropertyDescriptor(descObj, "v");
                const d2 = gopd(descObj, "g");
                const d3 = Object.getOwnPropertyDescriptor(descObj, "missing");
                if (!d1 || d1.value !== 7 || !d1.writable || !d2 || typeof d2.get !== "function" || d3 !== undefined) {
                  r2Ok = false;
                }
              }
              function tailThrow(fn) {
                return fn();
              }
              let tailErr = "";
              for (let i = 0; i < 30; i++) {
                try {
                  tailThrow(i === 29 ? 123 : () => 1);
                } catch (e) {
                  tailErr = e.name;
                }
              }

              console.log(
                ns1 === ns2,
                txt.default,
                ambigErr,
                order.join(","),
                nfcEq,
                cf1 && cf2 && cf3,
                tailSum,
                strRes,
                forInOut,
                inOk,
                r2Ok,
                tailErr
              );
            })();
            "#,
        )
        .expect("modules/promises/unicode/jit test executes");
    runtime.advance_time(1000).expect("microtasks drain");
    assert_eq!(
        runtime.logs().join("\n"),
        "true hello text SyntaxError tick1,after-empty true true 20000 ell|ell:lo:true:true:2:101:true a,c true true TypeError"
    );
}

#[test]
fn sparse_arrays_decorators_lookbehind_mapped_args_and_jit_leaves_follow_spec() {
    check(&[
        (
            "sparse arrays handle full uint32 length, non-configurable shrink, and methods",
            r#"
            "use strict";
            const a = [];
            a[4294967294] = "end";
            const big = new Array(4294967295);
            let pushOverflow = false;
            try { a.push("over"); } catch (e) { pushOverflow = e instanceof TypeError || e instanceof RangeError; }

            const b = [];
            Object.defineProperty(b, 100000, { value: "keep", configurable: false });
            let shrinkThrew = false;
            try { b.length = 50000; } catch (e) { shrinkThrew = e instanceof TypeError; }

            const c = [];
            c[70000] = 7;
            c[70002] = 9;
            function sparseForEach(arr) {
              const seen = [];
              arr.forEach((v, i) => seen.push(i + ":" + v));
              return seen.join(",");
            }
            let jitSparse = "";
            for (let i = 0; i < 40; i++) {
              jitSparse = sparseForEach(c);
            }
            console.log(
              a.length,
              big.length,
              pushOverflow,
              shrinkThrew,
              b.length,
              b[100000],
              c.indexOf(9),
              c.lastIndexOf(7),
              jitSparse
            );
            "#,
            "4294967295 4294967295 true true 100001 keep 70002 70000 70000:7,70002:9",
        ),
        (
            "stage-3 class and element decorators evaluate top-down and apply bottom-up",
            r#"
            const log = [];
            function tag(label) {
              log.push("eval:" + label);
              return function (value, ctx) {
                log.push("apply:" + label + ":" + ctx.kind + ":" + String(ctx.name) + ":" + ctx.static);
                if (ctx.kind === "method") {
                  return function (...args) {
                    return value.apply(this, args) + 10;
                  };
                }
                return value;
              };
            }
            class Holder {
              static #d(v, ctx) {
                log.push("priv:" + ctx.kind + ":" + String(ctx.name));
                return v;
              }
              static run() {
                @tag("c1")
                @(tag("c2"))
                class Box {
                  @Holder.#d
                  @tag("m1")
                  calc(x) {
                    return x * 2;
                  }
                  @tag("f1")
                  static count = 5;
                }
                return new Box().calc(3) + Box.count;
              }
            }
            console.log(Holder.run(), log.join("|"));
            "#,
            "21 eval:c1|eval:c2|eval:m1|apply:m1:method:calc:false|priv:method:calc|eval:f1|apply:f1:field:count:true|apply:c2:class:Box:undefined|apply:c1:class:Box:undefined",
        ),
        (
            "regexp lookbehind matches right-to-left with captures, backrefs, and named groups",
            r#"
            const m1 = "1053".match(/(?<=(\d+))(\d)$/);
            const m2 = "abcccba".match(/(?<=\1(\w+))cba/);
            const m3 = "foo123bar".match(/(?<=(?<num>\d+))bar/);
            const m4 = "ab".match(/(?<!a)b/);
            console.log(
              m1[0],
              m1[1],
              m1[2],
              m2 !== null && m2[1],
              m3.groups.num,
              m4 === null
            );
            "#,
            "3 105 3 c 123 true",
        ),
        (
            "mapped arguments stay live after non-configurable defineProperty under JIT",
            r#"
            function testMapped(a) {
              Object.defineProperty(arguments, "0", { configurable: false });
              a = 2;
              const desc = Object.getOwnPropertyDescriptor(arguments, "0");
              return arguments[0] + ":" + desc.value + ":" + desc.configurable + ":" + desc.writable;
            }
            let out = "";
            for (let i = 0; i < 40; i++) {
              out = testMapped(1);
            }
            console.log(out);
            "#,
            "2:2:false:true",
        ),
        (
            "jit leaf natives and shape bloom filter handle deletes and math edge cases",
            r#"
            function checkLeaves(o, fn, x, y) {
              const p = Object.getPrototypeOf(o);
              const h1 = o.hasOwnProperty("a");
              const h2 = Object.hasOwn(o, "b");
              const callRes = fn.call(o, x, y);
              const m =
                Math.floor(x) +
                Math.ceil(y) +
                Math.abs(-3) +
                Math.trunc(-2.9) +
                Math.sqrt(16) +
                Math.round(-0.5) +
                Math.imul(3, 4);
              const negZeroRound = Object.is(Math.round(-0.5), -0);
              const posZeroMax = Object.is(Math.max(-0, +0), +0);
              const negZeroMin = Object.is(Math.min(+0, -0), -0);
              return [p === Object.prototype, h1, h2, callRes, m, negZeroRound, posZeroMax, negZeroMin].join(",");
            }
            function addThis(a, b) {
              return this.a + a + b;
            }
            const obj = { a: 10, b: 20 };
            let res1 = "";
            for (let i = 0; i < 40; i++) {
              res1 = checkLeaves(obj, addThis, 1.8, 2.2);
            }
            delete obj.b;
            const res2 = checkLeaves(obj, addThis, 1.8, 2.2);
            console.log(res1, "|", res2);
            "#,
            "true,true,true,14,21,true,true,true | true,true,false,14,21,true,true,true",
        ),
    ]);
}

#[test]
fn errored_async_module_cycle_caches_identical_rejection_reason() {
    let document = Document::parse("<p id='status'></p>").expect("document");
    let mut bundle = ResourceBundle::default();
    let origin = AppUrl::parse(&format!("{APP_ORIGIN}/entry.mjs")).expect("entry url");
    bundle
        .insert(
            "/leaf.mjs",
            "application/javascript",
            b"import './root.mjs'; export const ok = 1;".to_vec(),
        )
        .expect("insert leaf");
    bundle
        .insert(
            "/root.mjs",
            "application/javascript",
            b"import './leaf.mjs'; await Promise.resolve(); throw new Error('cycle-boom');"
                .to_vec(),
        )
        .expect("insert root");
    let mut runtime =
        ScriptRuntime::with_resources(Rc::new(RefCell::new(document)), bundle, origin);
    runtime
        .execute(
            r#"
            (async () => {
              let firstErr = null;
              let secondErr = null;
              try {
                await import("./root.mjs");
              } catch (e) {
                firstErr = e;
              }
              try {
                await import("./leaf.mjs");
              } catch (e) {
                secondErr = e;
              }
              console.log(
                firstErr instanceof Error,
                firstErr && firstErr.message,
                firstErr === secondErr
              );
            })();
            "#,
        )
        .expect("async cycle test executes");
    runtime.advance_time(1000).expect("microtasks drain");
    assert_eq!(runtime.logs().join("\n"), "true cycle-boom true");
}

#[test]
fn es2025_modules_import_defer_attributes_and_top_level_using_work() {
    let document = Document::parse("").expect("document");
    let mut bundle = ResourceBundle::default();
    let origin = AppUrl::parse(&format!("{APP_ORIGIN}/entry.mjs")).expect("entry url");
    bundle
        .insert(
            "/lazy.mjs",
            "application/javascript",
            b"globalThis.log.push('lazy-eval'); export const x = 7;".to_vec(),
        )
        .expect("insert lazy");
    bundle
        .insert(
            "/lazy2.mjs",
            "application/javascript",
            b"globalThis.log.push('lazy2-eval'); export const y = 9;".to_vec(),
        )
        .expect("insert lazy2");
    bundle
        .insert(
            "/data.json",
            "application/json",
            br#"{"answer":42}"#.to_vec(),
        )
        .expect("insert json");
    bundle
        .insert("/note.txt", "text/plain", b"hello text".to_vec())
        .expect("insert text");
    bundle
        .insert("/bin.dat", "application/octet-stream", vec![1, 2, 3, 4])
        .expect("insert bytes");
    let source = r#"
        import defer * as lazy from "./lazy.mjs";
        import data from "./data.json" with { type: "json" };
        import note from "./note.txt" with { type: "text" };
        import raw from "./bin.dat" with { type: "bytes" };

        globalThis.log.push("after-imports:" + lazy[Symbol.toStringTag] + ":" + String(lazy.then));
        globalThis.log.push("lazy.x=" + lazy.x);

        const deferNs = await import.defer("./lazy2.mjs");
        globalThis.log.push("before-lazy2:" + String(deferNs.then));
        globalThis.log.push("lazy2.y=" + deferNs.y);

        using d1 = { [Symbol.dispose]() { globalThis.log.push("disp1"); } };
        await using d2 = { async [Symbol.asyncDispose]() { globalThis.log.push("disp2"); } };

        let freezeThrew = false;
        try { Object.freeze(lazy); } catch (e) { freezeThrew = e instanceof TypeError; }
        globalThis.log.push(
          "attrs:" + data.answer + ":" + note + ":" + raw.length + ":" + raw[3] + ":" + raw.buffer.immutable + ":" + freezeThrew
        );
    "#;
    bundle
        .insert(
            "/entry.mjs",
            "application/javascript",
            source.as_bytes().to_vec(),
        )
        .expect("insert entry");
    let mut runtime =
        ScriptRuntime::with_resources(Rc::new(RefCell::new(document)), bundle, origin.clone());
    runtime.execute("globalThis.log = [];").expect("init log");
    runtime
        .execute_module_source(source, origin)
        .expect("module executes");
    runtime.advance_time(1000).expect("microtasks drain");
    runtime
        .execute("console.log(globalThis.log.join('|'));")
        .expect("log result");
    assert_eq!(
        runtime.logs().join("\n"),
        "after-imports:Deferred Module:undefined|lazy-eval|lazy.x=7|before-lazy2:undefined|lazy2-eval|lazy2.y=9|attrs:42:hello text:4:4:true:true|disp2|disp1"
    );
}

#[test]
fn headers_get_set_cookie_iteration_and_request_json_work() {
    let document = Document::parse("").expect("document");
    let origin = AppUrl::parse(&format!("{APP_ORIGIN}/")).expect("origin");
    let mut runtime = ScriptRuntime::with_resources(
        Rc::new(RefCell::new(document)),
        ResourceBundle::default(),
        origin,
    );
    runtime
        .execute(
            r#"
            (async () => {
              const h = new Headers([["Set-Cookie", "a=1"], ["X-Test", "ok"], ["set-cookie", "b=2"]]);
              h.append("Set-Cookie", "c=3");
              const list1 = h.getSetCookie().join(",");
              const joined = h.get("set-cookie");
              const iter = [...h].map(([k, v]) => k + "=" + v).join(";");
              const resp = new Response("ok", { headers: h });
              const respCloneCookies = resp.clone().headers.getSetCookie().join(",");
              const req = new Request("https://app.ceri.invalid/api", {
                method: "POST",
                headers: h,
                body: JSON.stringify({ n: 99, tag: "ceri" }),
              });
              const reqClone = req.clone();
              const parsed = await req.json();
              const reqCloneCookies = reqClone.headers.getSetCookie().join(",");
              h.set("Set-Cookie", "solo=9");
              const afterSet = h.getSetCookie().join(",");
              h.delete("set-cookie");
              const afterDel = h.getSetCookie().length;
              let badJson = false;
              try {
                await new Request("https://app.ceri.invalid/bad", { method: "POST", body: "{bad" }).json();
              } catch (e) {
                badJson = e instanceof SyntaxError;
              }
              console.log([
                list1,
                joined,
                iter,
                respCloneCookies,
                reqCloneCookies,
                parsed.n + ":" + parsed.tag,
                afterSet,
                afterDel,
                badJson,
              ].join("|"));
            })();
            "#,
        )
        .expect("script executes");
    runtime.advance_time(1000).expect("microtasks drain");
    assert_eq!(
        runtime.logs().join("\n"),
        "a=1,b=2,c=3|a=1, b=2, c=3|set-cookie=a=1;set-cookie=b=2;set-cookie=c=3;x-test=ok|a=1,b=2,c=3|a=1,b=2,c=3|99:ceri|solo=9|0|true"
    );
}

#[test]
fn structured_clone_handles_cycles_shared_buffers_regexp_dataview_and_rejects_invalid() {
    let document = Document::parse("").expect("document");
    let mut runtime = ScriptRuntime::new(Rc::new(RefCell::new(document)));
    runtime
        .execute(
            r#"
            const shared = { v: 1 };
            const obj = { a: shared, b: shared };
            obj.self = obj;
            const arr = [1];
            arr.push(arr);
            obj.arr = arr;

            const m = new Map();
            m.set("self", m);
            const s = new Set();
            s.add(s);
            obj.m = m;
            obj.s = s;

            const re = /abc/gi;
            re.lastIndex = 5;
            obj.re = re;

            const buf = new ArrayBuffer(8);
            const u8 = new Uint8Array(buf, 2, 4);
            u8[0] = 11;
            u8[3] = 44;
            const dv = new DataView(buf, 2, 4);
            obj.u8 = u8;
            obj.dv = dv;
            obj.boxed = [new Boolean(false), new Number(7), new String("hi"), Object(10n)];

            const clone = structuredClone(obj);
            clone.u8[1] = 22;

            const tbuf = new ArrayBuffer(4);
            new Uint8Array(tbuf)[0] = 77;
            const tclone = structuredClone(tbuf, { transfer: [tbuf] });

            const imm = new ArrayBuffer(4).transferToImmutable();
            const rejects = [
              () => structuredClone(new WeakMap()),
              () => structuredClone(Promise.resolve(1)),
              () => structuredClone(new Proxy({}, {})),
              () => structuredClone(imm, { transfer: [imm] }),
            ].map((fn) => {
              try { fn(); return "ok"; } catch (e) { return e instanceof DOMException && e.code === 25 ? e.name : "wrong " + e.name; }
            });

            console.log([
              clone !== obj && clone.self === clone,
              clone.a === clone.b && clone.a !== shared,
              clone.arr[1] === clone.arr && clone.arr !== arr,
              clone.m.get("self") === clone.m && clone.m !== m,
              clone.s.has(clone.s) && clone.s !== s,
              clone.re.source + "/" + clone.re.flags + ":" + clone.re.lastIndex,
              clone.u8.buffer === clone.dv.buffer && clone.u8.buffer !== buf,
              clone.dv.getUint8(0) + "," + clone.dv.getUint8(1) + "," + clone.dv.getUint8(3) + ":" + dv.getUint8(1),
              clone.boxed[0].valueOf() + ":" + clone.boxed[1].valueOf() + ":" + clone.boxed[2].valueOf() + ":" + String(clone.boxed[3].valueOf()),
              tbuf.byteLength + ":" + new Uint8Array(tclone)[0],
              rejects.join(","),
            ].join("|"));
            "#,
        )
        .expect("structuredClone test executes");
    assert_eq!(
        runtime.logs().join("\n"),
        "true|true|true|true|true|abc/gi:0|true|11,22,44:0|false:7:hi:10|0:77|DataCloneError,DataCloneError,DataCloneError,DataCloneError"
    );
}

#[test]
fn subtle_crypto_hmac_and_dataview_digest_match_vectors() {
    let document = Document::parse("").expect("document");
    let mut runtime = ScriptRuntime::new(Rc::new(RefCell::new(document)));
    runtime
        .execute(
            r#"
            (async () => {
              const enc = (s) => new TextEncoder().encode(s);
              const hex = (buf) => Array.from(new Uint8Array(buf), (b) => b.toString(16).padStart(2, "0")).join("");

              // rfc 4231 test case 2 (hmac-sha-256)
              const key = await crypto.subtle.importKey(
                "raw",
                enc("Jefe"),
                { name: "HMAC", hash: "SHA-256" },
                true,
                ["sign", "verify"]
              );
              const sig = await crypto.subtle.sign("HMAC", key, enc("what do ya want for nothing?"));
              const ok = await crypto.subtle.verify("HMAC", key, sig, enc("what do ya want for nothing?"));
              const bad = await crypto.subtle.verify("HMAC", key, sig, enc("tampered"));

              const rawOut = hex(await crypto.subtle.exportKey("raw", key));
              const jwk = await crypto.subtle.exportKey("jwk", key);
              const reimported = await crypto.subtle.importKey(
                "jwk",
                jwk,
                { name: "HMAC", hash: "SHA-256" },
                false,
                ["verify"]
              );
              const jwkOk = await crypto.subtle.verify("HMAC", reimported, sig, enc("what do ya want for nothing?"));

              let nonExtractRejected = false;
              try { await crypto.subtle.exportKey("raw", reimported); } catch { nonExtractRejected = true; }
              let usageRejected = false;
              try { await crypto.subtle.sign("HMAC", reimported, enc("x")); } catch { usageRejected = true; }

              const gen = await crypto.subtle.generateKey({ name: "HMAC", hash: "SHA-256" }, true, ["sign", "verify"]);
              const genSig = await crypto.subtle.sign("HMAC", gen, enc("payload"));
              const genOk = await crypto.subtle.verify("HMAC", gen, genSig, enc("payload"));

              // dataview slice digest for "abc" inside "XabcY"
              const sliceBuf = enc("XabcY").buffer;
              const dvHash = hex(await crypto.subtle.digest("SHA-256", new DataView(sliceBuf, 1, 3)));

              console.log([
                hex(sig),
                ok,
                bad,
                rawOut,
                jwk.kty + ":" + jwk.alg,
                jwkOk,
                nonExtractRejected,
                usageRejected,
                genOk,
                dvHash,
              ].join("|"));
            })();
            "#,
        )
        .expect("subtle hmac test executes");
    runtime.advance_time(1000).expect("microtasks drain");
    assert_eq!(
        runtime.logs().join("\n"),
        "5bdcc146bf60754e6a042426089575c75a003f089d2739839dec58b964ec3843|true|false|4a656665|oct:HS256|true|true|true|true|ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad"
    );
}

#[test]
fn regexp_named_backref_respects_unicode_surrogate_boundaries_and_jit_object_array_leaves() {
    let document = Document::parse("<div id='box'><span>hi</span></div>").expect("document");
    let mut runtime = ScriptRuntime::new(Rc::new(RefCell::new(document)));
    runtime
        .execute(
            r#"
            const astral = "\u{1F600}";
            const pairMatch = /(?<c>.)\k<c>/u.test(astral + astral);
            const splitFail = /(?<c>.)\k<c>/u.test(astral + "\uD83D");

            const nodeNameGet = Object.getOwnPropertyDescriptor(Node.prototype, "nodeName").get;
            const firstChildGet = Object.getOwnPropertyDescriptor(Node.prototype, "firstChild").get;
            const el = document.getElementById("box");
            const arr = [1, NaN, -0, , "x"];

            function hot(o, a, node) {
              const k1 = Object.keys(o).join(",");
              const k2 = Object.getOwnPropertyNames(o).join(",");
              const c = Object.create(o);
              const idx = a.indexOf(0) + ":" + a.indexOf(NaN) + ":" + a.indexOf(undefined);
              const inc = a.includes(NaN) + ":" + a.includes(undefined) + ":" + a.includes("x");
              const has = Object.prototype.hasOwnProperty.call(o, "b");
              const tag = nodeNameGet.call(node) + ">" + nodeNameGet.call(firstChildGet.call(node));
              return [k1, k2, Object.getPrototypeOf(c) === o, idx, inc, has, tag].join("|");
            }

            const base = { b: 2, a: 1 };
            Object.defineProperty(base, "h", { value: 3, enumerable: false });
            let out = "";
            for (let i = 0; i < 40; i++) {
              out = hot(base, arr, el);
            }
            console.log(pairMatch + ":" + splitFail + "|" + out);
            "#,
        )
        .expect("named backref and jit leaf test executes");
    assert_eq!(
        runtime.logs().join("\n"),
        "true:false|b,a|b,a,h|true|2:-1:-1|true:true:true|true|DIV>SPAN"
    );
}

#[test]
fn structured_clone_separates_object_and_array_pools_and_rejects_sab_transfer() {
    let document = Document::parse("").expect("document");
    let mut runtime = ScriptRuntime::new(Rc::new(RefCell::new(document)));
    runtime
        .execute(
            r#"
            const objs = [];
            for (let i = 0; i < 600; i++) {
              objs.push({ kind: "obj", i });
            }
            const arrs = [];
            for (let i = 0; i < 3000; i++) {
              arrs.push([i, i + 1]);
            }
            const cloned = structuredClone({
              objs: objs.slice(0, 500),
              arrs: arrs.slice(1500, 2500),
            });
            let bad = 0;
            for (let i = 0; i < cloned.objs.length; i++) {
              const o = cloned.objs[i];
              if (Array.isArray(o) || o.kind !== "obj" || o.i !== i) bad++;
            }
            for (let i = 0; i < cloned.arrs.length; i++) {
              const a = cloned.arrs[i];
              if (!Array.isArray(a) || a[0] !== 1500 + i || a[1] !== 1501 + i) bad++;
            }

            // object-to-array edge with shared pool index must not turn into a self-cycle
            const edgeObj = { child: [10, 20] };
            const edgeClone = structuredClone(edgeObj);
            const edgeOk =
              !Array.isArray(edgeClone) &&
              Array.isArray(edgeClone.child) &&
              edgeClone.child !== edgeClone &&
              edgeClone.child[0] === 10 &&
              edgeClone.child[1] === 20;

            let sabTransferErr = "none";
            try {
              const sab = new SharedArrayBuffer(8);
              structuredClone(sab, { transfer: [sab] });
            } catch (e) {
              sabTransferErr = e.name;
            }

            console.log([bad, edgeOk, sabTransferErr].join("|"));
            "#,
        )
        .expect("structuredClone pool isolation test executes");
    assert_eq!(runtime.logs().join("\n"), "0|true|DataCloneError");
}

#[test]
fn webassembly_memory_buffers_can_be_copied_but_only_growth_detaches_them() {
    let document = Document::parse("").expect("document");
    let mut runtime = ScriptRuntime::new(Rc::new(RefCell::new(document)));
    runtime
        .execute(
            r#"
        (async () => {
            const memory = new WebAssembly.Memory({initial: 1, maximum: 2});
            const buffer = memory.buffer;
            const view = new Uint8Array(buffer);
            view[0] = 29;
            const port = new MessageChannel().port1;
            const ordinary = new ArrayBuffer(16);
            const results = [];
            for (const run of [
                () => buffer.transfer(),
                () => buffer.transferToFixedLength(),
                () => structuredClone(buffer, {transfer: [ordinary, buffer]}),
                () => port.postMessage(buffer, [buffer]),
                () => new ReadableStream({type: 'bytes', start(c) { c.enqueue(view); }}),
                () => new ReadableStream({type: 'bytes'}).getReader({mode: 'byob'}).read(view),
                () => new OfflineAudioContext(1, 100, 44100).decodeAudioData(buffer),
            ]) {
                try { await run(); results.push("detached"); }
                catch (error) { results.push(error.name); }
            }
            const copy = new Uint8Array(structuredClone(buffer));
            results.push(ordinary.byteLength, buffer.byteLength, copy[0]);
            copy[0] = 11;
            results.push(memory.grow(0), buffer.byteLength, new Uint8Array(memory.buffer)[0]);
            console.log(results.join());
        })();
    "#,
        )
        .unwrap();
    runtime.advance_time(1000).unwrap();
    assert_eq!(
        runtime.logs().join("\n"),
        "TypeError,TypeError,TypeError,TypeError,TypeError,TypeError,DataCloneError,0,65536,29,1,0,29"
    );
}

#[test]
fn webassembly_core_api_memory_table_global_simd_and_limits() {
    let document = Document::parse("").expect("document");
    let mut runtime = ScriptRuntime::new(Rc::new(RefCell::new(document)));
    runtime
        .execute(
            r#"
            (async () => {
              const out = [];

              // minimal valid module: (module (func (export "add") (param i32 i32) (result i32) local.get 0 local.get 1 i32.add))
              const addWasm = new Uint8Array([
                0x00,0x61,0x73,0x6d, 0x01,0x00,0x00,0x00,
                0x01,0x07,0x01, 0x60,0x02,0x7f,0x7f,0x01,0x7f,
                0x03,0x02,0x01,0x00,
                0x07,0x07,0x01, 0x03,0x61,0x64,0x64,0x00,0x00,
                0x0a,0x09,0x01, 0x07,0x00,0x20,0x00,0x20,0x01,0x6a,0x0b,
                // custom section "meta" with payload "ok"
                0x00,0x07, 0x04,0x6d,0x65,0x74,0x61, 0x6f,0x6b,
              ]);

              out.push(Object.prototype.toString.call(WebAssembly));
              out.push(WebAssembly.validate(addWasm));
              out.push(WebAssembly.validate(new Uint8Array([0, 1, 2, 3])));
              let sabErr = "";
              try { WebAssembly.validate(new SharedArrayBuffer(8)); } catch (e) { sabErr = e.name; }
              out.push(sabErr);

              const mod = await WebAssembly.compile(addWasm);
              out.push(mod instanceof WebAssembly.Module);
              out.push(WebAssembly.Module.exports(mod).map(e => e.name + ":" + e.kind).join(","));
              out.push(WebAssembly.Module.imports(mod).length);
              const secs = WebAssembly.Module.customSections(mod, "meta");
              out.push(secs.length + ":" + new TextDecoder().decode(new Uint8Array(secs[0])));

              const { module: m2, instance: inst } = await WebAssembly.instantiate(addWasm);
              out.push(m2 instanceof WebAssembly.Module && inst instanceof WebAssembly.Instance);
              out.push(Object.getPrototypeOf(inst.exports) === null && Object.isFrozen(inst.exports));
              out.push(inst.exports.add(19, 23));

              const inst2 = await WebAssembly.instantiate(mod);
              out.push(inst2 instanceof WebAssembly.Instance && inst2.exports.add(-5, 12) === 7);

              // error hierarchy
              const ce = new WebAssembly.CompileError("c");
              const le = new WebAssembly.LinkError("l");
              const re = new WebAssembly.RuntimeError("r");
              out.push(
                (ce instanceof Error) && (ce instanceof WebAssembly.CompileError) && ce.name === "CompileError" &&
                (le instanceof Error) && (le instanceof WebAssembly.LinkError) && le.name === "LinkError" &&
                (re instanceof Error) && (re instanceof WebAssembly.RuntimeError) && re.name === "RuntimeError"
              );

              let compileRejected = "";
              try { await WebAssembly.compile(new Uint8Array([0, 0])); } catch (e) { compileRejected = e.name; }
              out.push(compileRejected);

              // memory + live buffer coherence + grow(0) detach + host limit
              const mem = new WebAssembly.Memory({ initial: 1, maximum: 3 });
              const b0 = mem.buffer;
              new Uint32Array(b0)[0] = 0x12345678;
              const oldPages0 = mem.grow(0);
              const detached0 = b0.byteLength === 0 && mem.buffer !== b0;
              const preserved = new Uint32Array(mem.buffer)[0] === 0x12345678;
              const oldPages1 = mem.grow(2);
              let maxGrowErr = "";
              try { mem.grow(1); } catch (e) { maxGrowErr = e.name; }
              let hostLimitErr = "";
              try { new WebAssembly.Memory({ initial: 32768 }); } catch (e) { hostLimitErr = e.name; }
              out.push([oldPages0, detached0, preserved, oldPages1, mem.buffer.byteLength / 65536, maxGrowErr, hostLimitErr].join(","));

              // global: i32, i64 (bigint), mutable & immutable, valueof
              const gi32 = new WebAssembly.Global({ value: "i32", mutable: true }, 40);
              gi32.value = 42;
              const gi64 = new WebAssembly.Global({ value: "i64", mutable: false }, 9007199254740993n);
              let immutErr = "";
              try { gi64.value = 1n; } catch (e) { immutErr = e.name; }
              let i64NumErr = "";
              try { new WebAssembly.Global({ value: "i64" }, 5); } catch (e) { i64NumErr = e.name; }
              out.push([gi32.value, gi32.valueOf(), gi64.value.toString(), immutErr, i64NumErr].join(","));

              // 128-bit simd over imported memory: v128.load(0) + v128.load(16) -> v128.store(32)
              const sec = (id, body) => [id, body.length, ...body];
              const fnBody = (ops) => [ops.length + 2, 0x00, ...ops, 0x0b];
              const simdBody = fnBody([
                0x41,0x20, // dst = 32
                0x41,0x00, 0xfd,0x00,0x02,0x00, // v128.load align=2 offset=0
                0x41,0x10, 0xfd,0x00,0x02,0x00, // v128.load align=2 offset=0
                0xfd,0xae,0x01, // i32x4.add
                0xfd,0x0b,0x02,0x00, // v128.store align=2 offset=0
              ]);
              const simdWasm = new Uint8Array([
                0x00,0x61,0x73,0x6d, 0x01,0x00,0x00,0x00,
                ...sec(1, [0x01, 0x60,0x00,0x00]),
                ...sec(2, [0x01, 0x03,0x65,0x6e,0x76, 0x03,0x6d,0x65,0x6d, 0x02,0x00,0x01]),
                ...sec(3, [0x01, 0x00]),
                ...sec(7, [0x01, 0x04,0x73,0x69,0x6d,0x64, 0x00,0x00]),
                ...sec(10, [0x01, ...simdBody]),
              ]);
              const simdMem = new WebAssembly.Memory({ initial: 1 });
              const u32 = new Uint32Array(simdMem.buffer);
              u32.set([10, 20, 30, 40], 0);
              u32.set([1, 2, 3, 4], 4);
              const simdInst = new WebAssembly.Instance(new WebAssembly.Module(simdWasm), { env: { mem: simdMem } });
              simdInst.exports.simd();
              out.push(Array.from(u32.slice(8, 12)).join(","));

              // fuel exhaustion trap -> runtime error: (module (func (export "spin") (loop (br 0))))
              const spinWasm = new Uint8Array([
                0x00,0x61,0x73,0x6d, 0x01,0x00,0x00,0x00,
                0x01,0x04,0x01, 0x60,0x00,0x00,
                0x03,0x02,0x01,0x00,
                0x07,0x08,0x01, 0x04,0x73,0x70,0x69,0x6e,0x00,0x00,
                0x0a,0x09,0x01, 0x07,0x00,0x03,0x40,0x0c,0x00,0x0b,0x0b,
              ]);
              let fuelErr = "";
              try {
                new WebAssembly.Instance(new WebAssembly.Module(spinWasm)).exports.spin();
              } catch (e) {
                fuelErr = e instanceof WebAssembly.RuntimeError ? "RuntimeError" : e.name;
              }
              out.push(fuelErr);

              // start trap validates true without running start, fails instantiation with runtime error
              const trapStart = new Uint8Array([
                0x00,0x61,0x73,0x6d, 0x01,0x00,0x00,0x00,
                ...sec(1, [0x01, 0x60,0x00,0x00]),
                ...sec(3, [0x01, 0x00]),
                ...sec(8, [0x00]),
                ...sec(10, [0x01, ...fnBody([0x00])]),
              ]);
              const trapValid = WebAssembly.validate(trapStart);
              const trapMod = new WebAssembly.Module(trapStart);
              let trapInstErr = "";
              try { new WebAssembly.Instance(trapMod); } catch (e) { trapInstErr = e instanceof WebAssembly.RuntimeError ? "RuntimeError" : e.name; }

              // link error on missing/incompatible imports, v128 type error across js boundary
              let linkErr = "";
              try { new WebAssembly.Instance(new WebAssembly.Module(simdWasm), { env: { mem: 123 } }); } catch (e) { linkErr = e instanceof WebAssembly.LinkError ? "LinkError" : e.name; }
              let v128Err = "";
              try { new WebAssembly.Global({ value: "v128" }); } catch (e) { v128Err = e.name; }

              // wasm-side memory.grow detaches previous js array buffer on next .buffer read
              const growWasm = new Uint8Array([
                0x00,0x61,0x73,0x6d, 0x01,0x00,0x00,0x00,
                ...sec(1, [0x01, 0x60,0x01,0x7f,0x01,0x7f]),
                ...sec(3, [0x01, 0x00]),
                ...sec(5, [0x01, 0x00,0x01]),
                ...sec(7, [0x02, 0x03,0x6d,0x65,0x6d,0x02,0x00, 0x04,0x67,0x72,0x6f,0x77,0x00,0x00]),
                ...sec(10, [0x01, ...fnBody([0x20,0x00, 0x40,0x00])]),
              ]);
              const growInst = new WebAssembly.Instance(new WebAssembly.Module(growWasm));
              const oldBuf = growInst.exports.mem.buffer;
              const prevP = growInst.exports.grow(1);
              const newBuf = growInst.exports.mem.buffer;
              out.push([trapValid, trapInstErr, linkErr, v128Err, prevP, oldBuf.byteLength === 0, newBuf.byteLength / 65536].join(","));

              console.log(out.join("|"));
            })();
            "#,
        )
        .expect("webassembly core api test executes");
    runtime.advance_time(1000).expect("microtasks drain");
    assert_eq!(
        runtime.logs().join("\n"),
        "[object WebAssembly]|true|false|TypeError|true|add:function|0|1:ok|true|true|42|true|true|CompileError|1,true,true,1,3,RangeError,RangeError|42,42,9007199254740993,TypeError,TypeError|11,22,33,44|RuntimeError|true,RuntimeError,LinkError,TypeError,1,true,2"
    );
}

#[test]
fn webassembly_reentrant_imports_tables_refs_and_multi_realm_gc_safety() {
    let document = Document::parse("").expect("document");
    let mut runtime = ScriptRuntime::new(Rc::new(RefCell::new(document)));
    runtime.install_test262_host();
    runtime
        .execute(
            r#"
            const out = [];

            // reentrant host import + multi-value + exception propagation + table + externref
            // (module
            //   (import "env" "cb" (func $cb (param i32) (result i32 i32)))
            //   (import "env" "g" (global $g (mut i32)))
            //   (table (export "tbl") 2 funcref)
            //   (elem (i32.const 0) $internal)
            //   (func $internal (param i32) (result i32) local.get 0 i32.const 100 i32.add)
            //   (func (export "run") (param i32) (result i32 i32)
            //     local.get 0 call $cb
            //     global.get $g i32.add)
            //   (func (export "call_tbl") (param i32 i32) (result i32)
            //     local.get 1 local.get 0 call_indirect (param i32) (result i32))
            //   (func (export "ext_null") (param externref) (result i32) local.get 0 ref.is_null)
            //   (func (export "ext_id") (param externref) (result externref) local.get 0))
            const sec = (id, body) => [id, body.length, ...body];
            const fnBody = (ops) => [ops.length + 2, 0x00, ...ops, 0x0b];
            const complexWasm = new Uint8Array([
              0x00,0x61,0x73,0x6d, 0x01,0x00,0x00,0x00,
              ...sec(1, [
                0x05,
                0x60,0x01,0x7f,0x02,0x7f,0x7f,
                0x60,0x01,0x7f,0x01,0x7f,
                0x60,0x02,0x7f,0x7f,0x01,0x7f,
                0x60,0x01,0x6f,0x01,0x7f,
                0x60,0x01,0x6f,0x01,0x6f,
              ]),
              ...sec(2, [
                0x02,
                0x03,0x65,0x6e,0x76, 0x02,0x63,0x62, 0x00,0x00,
                0x03,0x65,0x6e,0x76, 0x01,0x67, 0x03,0x7f,0x01,
              ]),
              ...sec(3, [0x05, 0x01,0x00,0x02,0x03,0x04]),
              ...sec(4, [0x01, 0x70,0x00,0x02]),
              ...sec(7, [
                0x05,
                0x03,0x74,0x62,0x6c, 0x01,0x00,
                0x03,0x72,0x75,0x6e, 0x00,0x02,
                0x08,0x63,0x61,0x6c,0x6c,0x5f,0x74,0x62,0x6c, 0x00,0x03,
                0x08,0x65,0x78,0x74,0x5f,0x6e,0x75,0x6c,0x6c, 0x00,0x04,
                0x06,0x65,0x78,0x74,0x5f,0x69,0x64, 0x00,0x05,
              ]),
              ...sec(9, [0x01, 0x00,0x41,0x00,0x0b, 0x01,0x01]),
              ...sec(10, [
                0x05,
                // $internal: local.get 0; i32.const 100; i32.add
                ...fnBody([0x20,0x00, 0x41,0xe4,0x00, 0x6a]),
                // run: local.get 0; call 0 ($cb); global.get 0; i32.add
                ...fnBody([0x20,0x00, 0x10,0x00, 0x23,0x00, 0x6a]),
                // call_tbl: local.get 1; local.get 0; call_indirect type 1 table 0
                ...fnBody([0x20,0x01, 0x20,0x00, 0x11,0x01,0x00]),
                // ext_null: local.get 0; ref.is_null
                ...fnBody([0x20,0x00, 0xd1]),
                // ext_id: local.get 0
                ...fnBody([0x20,0x00]),
              ]),
            ]);

            const sharedGlobal = new WebAssembly.Global({ value: "i32", mutable: true }, 5);
            let shouldThrow = false;
            const mod = new WebAssembly.Module(complexWasm);
            let inst = new WebAssembly.Instance(mod, {
              env: {
                g: sharedGlobal,
                cb(x) {
                  $262.gc();
                  if (shouldThrow) throw new Error("host-boom");
                  return [x + 1, x * 2];
                },
              },
            });

            const runFn = inst.exports.run;
            const tbl = inst.exports.tbl;
            const callTbl = inst.exports.call_tbl;
            const extNull = inst.exports.ext_null;
            const extId = inst.exports.ext_id;

            // drop strong js reference to instance and force gc while keeping exported functions
            inst = null;
            $262.gc();
            out.push(runFn(7).join(",")); // [8, 14 + 5 = 19]

            shouldThrow = true;
            let caught = "";
            try { runFn(1); } catch (e) { caught = e.message; }
            shouldThrow = false;
            out.push(caught);

            // un-exported internal function in table + identity + null trap
            const internalFn = tbl.get(0);
            out.push(internalFn === tbl.get(0));
            out.push(internalFn(23));
            out.push(callTbl(0, 9));
            let nullTrap = "";
            try { callTbl(1, 9); } catch (e) { nullTrap = e instanceof WebAssembly.RuntimeError ? "RuntimeError" : e.name; }
            out.push(nullTrap);

            // externref null vs undefined vs object across gc
            const token = { tag: "alive" };
            const extTbl = new WebAssembly.Table({ element: "externref", initial: 2, maximum: 4 });
            out.push(extTbl.get(0) === undefined);
            extTbl.set(0, token);
            extTbl.set(1, null);
            extTbl.grow(1, "grown");
            $262.gc();
            out.push(extTbl.length + ":" + (extTbl.get(0) === token) + ":" + extTbl.get(1) + ":" + extTbl.get(2));
            out.push(extNull(null) + ":" + extNull(undefined) + ":" + extNull(token) + ":" + (extId(token) === token));

            // multi-realm isolation and gc safety
            const other = $262.createRealm();
            const rMod = other.evalScript(`new WebAssembly.Module(new Uint8Array([0,97,115,109,1,0,0,0]))`);
            const rErr = other.evalScript(`new WebAssembly.CompileError("other")`);
            const otherWasm = other.global.WebAssembly;
            delete other.global.WebAssembly;
            $262.gc();
            out.push(
              (rMod instanceof otherWasm.Module) &&
              !(rMod instanceof WebAssembly.Module) &&
              (rErr instanceof otherWasm.CompileError) &&
              !(rErr instanceof WebAssembly.CompileError) &&
              (new WebAssembly.Instance(rMod) instanceof WebAssembly.Instance)
            );

            console.log(out.join("|"));
            "#,
        )
        .expect("webassembly reentrant and multi-realm gc test executes");
    assert_eq!(
        runtime.logs().join("\n"),
        "8,19|host-boom|true|123|109|RuntimeError|true|3:true:null:grown|1:0:0:true|true"
    );
}

#[test]
fn streams_compression_formats_validation_and_url_can_parse() {
    let document = Document::parse("").expect("document");
    let mut runtime = ScriptRuntime::new(Rc::new(RefCell::new(document)));
    runtime
        .execute(
            r#"
            (async () => {
              const out = [];
              const enc = new TextEncoder();
              const dec = new TextDecoder();

              const readAll = async (stream) => {
                const chunks = [];
                let total = 0;
                for await (const chunk of stream) {
                  chunks.push(chunk);
                  total += chunk.byteLength;
                }
                const merged = new Uint8Array(total);
                let off = 0;
                for (const c of chunks) {
                  merged.set(c, off);
                  off += c.byteLength;
                }
                return merged;
              };

              // writable stream backpressure ready, write, close, abort
              const sinkLog = [];
              const ws = new WritableStream(
                {
                  write(chunk) {
                    return new Promise((resolve) =>
                      setTimeout(() => { sinkLog.push(chunk); resolve(); }, 0)
                    );
                  },
                  close() { sinkLog.push("END"); },
                },
                new CountQueuingStrategy({ highWaterMark: 1 })
              );
              const writer = ws.getWriter();
              const p1 = writer.write("A");
              const dsFull = writer.desiredSize;
              await writer.ready;
              const p2 = writer.write("B");
              await Promise.all([p1, p2]);
              await writer.close();
              await writer.closed;
              out.push(sinkLog.join("") + ":" + dsFull);

              // transform stream readable/writable + flush
              const ts = new TransformStream({
                transform(chunk, ctrl) { ctrl.enqueue(chunk.toUpperCase()); },
                flush(ctrl) { ctrl.enqueue("!"); },
              });
              const tw = ts.writable.getWriter();
              tw.write("hi");
              tw.write("5");
              tw.close();
              const tParts = [];
              for await (const part of ts.readable) tParts.push(part);
              out.push(tParts.join(""));

              // compression + decompression streams across all 3 formats + instanceof
              const sample = "hello streams ".repeat(60);
              for (const fmt of ["gzip", "deflate", "deflate-raw"]) {
                const cs = new CompressionStream(fmt);
                const ds = new DecompressionStream(fmt);
                const cw = cs.writable.getWriter();
                cw.write(enc.encode(sample.slice(0, 120)));
                cw.write(enc.encode(sample.slice(120)));
                cw.close();
                const compressed = await readAll(cs.readable);
                const dw = ds.writable.getWriter();
                dw.write(compressed);
                dw.close();
                const roundtrip = dec.decode(await readAll(ds.readable));
                out.push(
                  fmt + ":" + (cs instanceof CompressionStream) + ":" +
                  (ds instanceof DecompressionStream) + ":" + (roundtrip === sample)
                );
              }

              // multi-member gzip + corrupt crc & trailing garbage rejection
              const compressOne = async (fmt, text) => {
                const cs = new CompressionStream(fmt);
                const w = cs.writable.getWriter();
                w.write(enc.encode(text));
                w.close();
                return readAll(cs.readable);
              };
              const gz1 = await compressOne("gzip", "part1-");
              const gz2 = await compressOne("gzip", "part2");
              const multi = new Uint8Array(gz1.length + gz2.length);
              multi.set(gz1, 0);
              multi.set(gz2, gz1.length);
              const dsMulti = new DecompressionStream("gzip");
              const mw = dsMulti.writable.getWriter();
              mw.write(multi);
              mw.close();
              out.push(dec.decode(await readAll(dsMulti.readable)));

              const badCrc = new Uint8Array(gz1);
              badCrc[badCrc.length - 5] ^= 0xff;
              let crcErr = false;
              try {
                const dsBad = new DecompressionStream("gzip");
                const bw = dsBad.writable.getWriter();
                bw.write(badCrc);
                await Promise.all([bw.close(), readAll(dsBad.readable)]);
              } catch {
                crcErr = true;
              }
              const raw = await compressOne("deflate-raw", "raw");
              const rawGarbage = new Uint8Array(raw.length + 2);
              rawGarbage.set(raw, 0);
              rawGarbage[raw.length] = 0xaa;
              let rawErr = false;
              try {
                const dsRaw = new DecompressionStream("deflate-raw");
                const rw = dsRaw.writable.getWriter();
                rw.write(rawGarbage);
                await Promise.all([rw.close(), readAll(dsRaw.readable)]);
              } catch {
                rawErr = true;
              }
              out.push(crcErr + ":" + rawErr);

              // url.canparse & url.parse including 0-arg type error
              let canParse0 = "";
              try { URL.canParse(); } catch (e) { canParse0 = e.name; }
              let parse0 = "";
              try { URL.parse(); } catch (e) { parse0 = e.name; }
              out.push([
                URL.canParse("https://example.com/a"),
                URL.canParse("/rel", "https://example.com/x/y"),
                URL.canParse("/rel"),
                URL.canParse("/rel", "bad-base"),
                URL.canParse(undefined),
                canParse0,
                parse0,
              ].join(","));

              console.log(out.join("|"));
            })();
            "#,
        )
        .expect("streams and url canParse test executes");
    runtime
        .advance_time(1000)
        .expect("timers and microtasks drain");
    assert_eq!(
        runtime.logs().join("\n"),
        "ABEND:0|HI5!|gzip:true:true:true|deflate:true:true:true|deflate-raw:true:true:true|part1-part2|true:true|true,true,false,false,false,TypeError,TypeError"
    );
}

#[cfg(feature = "webgpu")]
#[test]
fn webgpu_compute_indirect_storage_texture_and_buffer_lifecycle() {
    let document = Document::parse("<p id='status'></p>").expect("document");
    let mut runtime = ScriptRuntime::new(Rc::new(RefCell::new(document)));
    runtime
        .execute(
            r#"
            (async () => {
              const out = [];
              out.push(
                navigator.gpu instanceof GPU,
                GPUBufferUsage.STORAGE === 0x80,
                GPUTextureUsage.STORAGE_BINDING === 0x08,
                GPUMapMode.READ === 1 && GPUMapMode.WRITE === 2,
                GPUShaderStage.COMPUTE === 4
              );

              async function runCompute(opts) {
                const adapter = await navigator.gpu.requestAdapter(opts);
                const device = await adapter.requestDevice({ label: "comp-dev" });
                const info = adapter.info;
                const okTypes = (adapter instanceof GPUAdapter)
                  && (info instanceof GPUAdapterInfo)
                  && (device instanceof GPUDevice)
                  && (device.queue instanceof GPUQueue)
                  && device.label === "comp-dev"
                  && device.limits.maxBufferSize > 0;

                // mapped upload + uniform + compute dispatch + indirect dispatch
                const inBuf = device.createBuffer({
                  size: 16,
                  usage: GPUBufferUsage.STORAGE | GPUBufferUsage.COPY_DST,
                  mappedAtCreation: true,
                });
                const initRange = inBuf.getMappedRange();
                new Uint32Array(initRange).set([3, 5, 7, 11]);
                inBuf.unmap();
                const detachedInit = initRange.byteLength === 0 && inBuf.mapState === "unmapped";

                const uniBuf = device.createBuffer({
                  size: 16,
                  usage: GPUBufferUsage.UNIFORM | GPUBufferUsage.COPY_DST,
                });
                device.queue.writeBuffer(uniBuf, 0, new Uint32Array([10, 0, 0, 0]));

                const outBuf = device.createBuffer({
                  size: 16,
                  usage: GPUBufferUsage.STORAGE | GPUBufferUsage.COPY_SRC,
                });
                const readBuf = device.createBuffer({
                  size: 16,
                  usage: GPUBufferUsage.COPY_DST | GPUBufferUsage.MAP_READ,
                });
                const indirectBuf = device.createBuffer({
                  size: 12,
                  usage: GPUBufferUsage.INDIRECT | GPUBufferUsage.COPY_DST,
                });
                device.queue.writeBuffer(indirectBuf, 0, new Uint32Array([1, 1, 1]));

                const module = device.createShaderModule({
                  code: `
                    @group(0) @binding(0) var<storage, read> src: array<u32>;
                    @group(0) @binding(1) var<uniform> factor: vec4<u32>;
                    @group(0) @binding(2) var<storage, read_write> dst: array<u32>;
                    @compute @workgroup_size(4, 1, 1)
                    fn main(@builtin(global_invocation_id) gid: vec3<u32>) {
                      dst[gid.x] = src[gid.x] * factor.x + gid.x;
                    }
                  `,
                });
                const compInfo = await module.getCompilationInfo();
                const bgl = device.createBindGroupLayout({
                  entries: [
                    { binding: 0, visibility: GPUShaderStage.COMPUTE, buffer: { type: "read-only-storage" } },
                    { binding: 1, visibility: GPUShaderStage.COMPUTE, buffer: { type: "uniform" } },
                    { binding: 2, visibility: GPUShaderStage.COMPUTE, buffer: { type: "storage" } },
                  ],
                });
                const pl = device.createPipelineLayout({ bindGroupLayouts: [bgl] });
                const pipe = await device.createComputePipelineAsync({
                  layout: pl,
                  compute: { module, entryPoint: "main" },
                });
                const bg = device.createBindGroup({
                  layout: bgl,
                  entries: [
                    { binding: 0, resource: { buffer: inBuf } },
                    { binding: 1, resource: { buffer: uniBuf } },
                    { binding: 2, resource: { buffer: outBuf } },
                  ],
                });
                const enc = device.createCommandEncoder({ label: "enc" });
                const pass = enc.beginComputePass();
                pass.setPipeline(pipe);
                pass.setBindGroup(0, bg);
                pass.dispatchWorkgroupsIndirect(indirectBuf, 0);
                pass.end();
                enc.copyBufferToBuffer(outBuf, 0, readBuf, 0, 16);
                device.queue.submit([enc.finish()]);
                await device.queue.onSubmittedWorkDone();

                const mapPromise = readBuf.mapAsync(GPUMapMode.READ);
                const sawPending = readBuf.mapState === "pending";
                await mapPromise;
                const sawMapped = readBuf.mapState === "mapped";
                const mapped = readBuf.getMappedRange();
                const values = Array.from(new Uint32Array(mapped)).join(",");
                readBuf.unmap();
                const detachedRead = mapped.byteLength === 0 && readBuf.mapState === "unmapped";

                // storage texture compute write + readback
                const dstTex = device.createTexture({
                  size: [4, 2],
                  format: "rgba8unorm",
                  usage: GPUTextureUsage.STORAGE_BINDING | GPUTextureUsage.COPY_SRC,
                });
                const texShader = device.createShaderModule({
                  code: `
                    @group(0) @binding(0) var out_tex: texture_storage_2d<rgba8unorm, write>;
                    @compute @workgroup_size(4, 2, 1)
                    fn main(@builtin(global_invocation_id) gid: vec3<u32>) {
                      textureStore(out_tex, vec2<u32>(gid.x, gid.y), vec4<f32>(1.0, 0.0, 0.25, 1.0));
                    }
                  `,
                });
                const texPipe = device.createComputePipeline({
                  layout: "auto",
                  compute: { module: texShader, entryPoint: "main" },
                });
                const texBg = device.createBindGroup({
                  layout: texPipe.getBindGroupLayout(0),
                  entries: [{ binding: 0, resource: dstTex.createView() }],
                });
                const texRb = device.createBuffer({
                  size: 4 * 2 * 4,
                  usage: GPUBufferUsage.COPY_DST | GPUBufferUsage.MAP_READ,
                });
                const enc2 = device.createCommandEncoder();
                const cp2 = enc2.beginComputePass();
                cp2.setPipeline(texPipe);
                cp2.setBindGroup(0, texBg);
                cp2.dispatchWorkgroups(1, 1, 1);
                cp2.end();
                enc2.copyTextureToBuffer({ texture: dstTex }, { buffer: texRb, bytesPerRow: 16 }, [4, 2]);
                device.queue.submit([enc2.finish()]);
                await texRb.mapAsync(GPUMapMode.READ);
                const px = Array.from(new Uint8Array(texRb.getMappedRange()).slice(0, 4)).join(",");
                texRb.unmap();

                // error scope + device destroy / lost
                device.pushErrorScope("validation");
                let caughtBadMap = false;
                try {
                  await outBuf.mapAsync(GPUMapMode.READ);
                } catch (e) {
                  caughtBadMap = e.name === "OperationError";
                }
                const err = await device.popErrorScope();
                const lostPromise = device.lost;
                device.destroy();
                const lostInfo = await lostPromise;

                return [
                  okTypes,
                  detachedInit,
                  compInfo.messages.length === 0,
                  sawPending,
                  sawMapped,
                  values,
                  detachedRead,
                  px,
                  caughtBadMap,
                  err !== null && err.message.length > 0,
                  lostInfo.reason,
                ].join(":");
              }

              out.push(await runCompute({}));
              out.push(await runCompute({ powerPreference: "software" }));
              console.log(out.join("|"));
            })();
            "#,
        )
        .expect("webgpu compute script executes");
    runtime.advance_time(1000).expect("webgpu microtasks drain");
    let expected_run =
        "true:true:true:true:true:30,51,72,113:true:255,0,64,255:true:true:destroyed";
    assert_eq!(
        runtime.logs().join("\n"),
        format!("true|true|true|true|true|{expected_run}|{expected_run}")
    );
}

#[cfg(feature = "webgpu")]
#[test]
fn webgpu_render_to_texture_depth_sampler_and_msaa4() {
    let document = Document::parse("<p id='status'></p>").expect("document");
    let mut runtime = ScriptRuntime::new(Rc::new(RefCell::new(document)));
    runtime
        .execute(
            r#"
            (async () => {
              async function runRender(opts) {
              const adapter = await navigator.gpu.requestAdapter(opts);
              const device = await adapter.requestDevice();

              async function readCenterPixel(tex, w, h) {
                const rb = device.createBuffer({
                  size: w * h * 4,
                  usage: GPUBufferUsage.COPY_DST | GPUBufferUsage.MAP_READ,
                });
                const enc = device.createCommandEncoder();
                enc.copyTextureToBuffer({ texture: tex }, { buffer: rb, bytesPerRow: w * 4 }, [w, h]);
                device.queue.submit([enc.finish()]);
                await rb.mapAsync(GPUMapMode.READ);
                const data = new Uint8Array(rb.getMappedRange());
                const off = ((Math.floor(h / 2) * w) + Math.floor(w / 2)) * 4;
                const px = [data[off], data[off + 1], data[off + 2], data[off + 3]].join(",");
                rb.unmap();
                rb.destroy();
                return px;
              }

              // 1. solid uniform wgsl render pass
              const solidTex = device.createTexture({
                size: [4, 4],
                format: "rgba8unorm",
                usage: GPUTextureUsage.RENDER_ATTACHMENT | GPUTextureUsage.COPY_SRC,
              });
              const solidShader = device.createShaderModule({
                code: `
                  @group(0) @binding(0) var<uniform> color: vec4<f32>;
                  @vertex fn vs_main(@builtin(vertex_index) vi: u32) -> @builtin(position) vec4<f32> {
                    return vec4<f32>(0.0, 0.0, 0.0, 1.0);
                  }
                  @fragment fn fs_main() -> @location(0) vec4<f32> {
                    return color;
                  }
                `,
              });
              const colorBuf = device.createBuffer({
                size: 16,
                usage: GPUBufferUsage.UNIFORM | GPUBufferUsage.COPY_DST,
              });
              device.queue.writeBuffer(colorBuf, 0, new Float32Array([0.0, 1.0, 0.0, 1.0]));
              const solidPipe = device.createRenderPipeline({
                layout: "auto",
                vertex: { module: solidShader, entryPoint: "vs_main" },
                fragment: { module: solidShader, entryPoint: "fs_main", targets: [{ format: "rgba8unorm" }] },
              });
              const solidBg = device.createBindGroup({
                layout: solidPipe.getBindGroupLayout(0),
                entries: [{ binding: 0, resource: { buffer: colorBuf } }],
              });
              const enc1 = device.createCommandEncoder();
              const rp1 = enc1.beginRenderPass({
                colorAttachments: [{
                  view: solidTex.createView(),
                  loadOp: "clear",
                  clearValue: { r: 0, g: 0, b: 0, a: 1 },
                  storeOp: "store",
                }],
              });
              rp1.setPipeline(solidPipe);
              rp1.setBindGroup(0, solidBg);
              rp1.draw(3);
              rp1.end();
              device.queue.submit([enc1.finish()]);
              const p1 = await readCenterPixel(solidTex, 4, 4);

              // 2. 3d vertex-colored triangles with depth test + msaa 4x resolve
              const msaaTex = device.createTexture({
                size: [8, 8],
                sampleCount: 4,
                format: "rgba8unorm",
                usage: GPUTextureUsage.RENDER_ATTACHMENT,
              });
              const depthTex = device.createTexture({
                size: [8, 8],
                sampleCount: 4,
                format: "depth24plus",
                usage: GPUTextureUsage.RENDER_ATTACHMENT,
              });
              const resolveTex = device.createTexture({
                size: [8, 8],
                sampleCount: 1,
                format: "rgba8unorm",
                usage: GPUTextureUsage.RENDER_ATTACHMENT | GPUTextureUsage.COPY_SRC,
              });
              const v3Shader = device.createShaderModule({
                code: `
                  @vertex fn vs_main(@location(0) pos: vec3<f32>, @location(1) col: vec4<f32>) -> @builtin(position) vec4<f32> {
                    return vec4<f32>(pos, 1.0);
                  }
                  @fragment fn fs_main() -> @location(0) vec4<f32> {
                    return vec4<f32>(1.0, 0.0, 0.0, 1.0);
                  }
                `,
              });
              const v3Pipe = await device.createRenderPipelineAsync({
                layout: "auto",
                vertex: { module: v3Shader, entryPoint: "vs_main" },
                fragment: { module: v3Shader, entryPoint: "fs_main", targets: [{ format: "rgba8unorm" }] },
                depthStencil: { format: "depth24plus", depthWriteEnabled: true, depthCompare: "less" },
                multisample: { count: 4 },
              });
              // near red fullscreen triangle (z=0.2) then far blue fullscreen triangle (z=0.8)
              const verts = new Float32Array([
                -1, -1, 0.2, 1, 0, 0, 1,
                 3, -1, 0.2, 1, 0, 0, 1,
                -1,  3, 0.2, 1, 0, 0, 1,
                -1, -1, 0.8, 0, 0, 1, 1,
                 3, -1, 0.8, 0, 0, 1, 1,
                -1,  3, 0.8, 0, 0, 1, 1,
              ]);
              const vbuf = device.createBuffer({
                size: verts.byteLength,
                usage: GPUBufferUsage.VERTEX | GPUBufferUsage.COPY_DST,
              });
              device.queue.writeBuffer(vbuf, 0, verts);
              const enc2 = device.createCommandEncoder();
              const rp2 = enc2.beginRenderPass({
                colorAttachments: [{
                  view: msaaTex.createView(),
                  resolveTarget: resolveTex.createView(),
                  loadOp: "clear",
                  clearValue: [0, 0, 0, 1],
                  storeOp: "discard",
                }],
                depthStencilAttachment: {
                  view: depthTex.createView(),
                  depthLoadOp: "clear",
                  depthClearValue: 1.0,
                  depthStoreOp: "store",
                },
              });
              rp2.setPipeline(v3Pipe);
              rp2.setVertexBuffer(0, vbuf);
              rp2.draw(6);
              rp2.end();
              device.queue.submit([enc2.finish()]);
              const p2 = await readCenterPixel(resolveTex, 8, 8);

              // 3. textured quad with sampler
              const srcTex = device.createTexture({
                size: [2, 2],
                format: "rgba8unorm",
                usage: GPUTextureUsage.TEXTURE_BINDING | GPUTextureUsage.COPY_DST,
              });
              device.queue.writeTexture(
                { texture: srcTex },
                new Uint8Array([
                  10, 20, 200, 255,  10, 20, 200, 255,
                  10, 20, 200, 255,  10, 20, 200, 255,
                ]),
                { bytesPerRow: 8 },
                [2, 2]
              );
              const sampler = device.createSampler({ magFilter: "nearest", minFilter: "nearest" });
              const outQuad = device.createTexture({
                size: [4, 4],
                format: "rgba8unorm",
                usage: GPUTextureUsage.RENDER_ATTACHMENT | GPUTextureUsage.COPY_SRC,
              });
              const quadShader = device.createShaderModule({
                code: `
                  @group(0) @binding(0) var t: texture_2d<f32>;
                  @group(0) @binding(1) var s: sampler;
                  @vertex fn vs_main(@builtin(vertex_index) vi: u32) -> @builtin(position) vec4<f32> {
                    return vec4<f32>(0.0, 0.0, 0.0, 1.0);
                  }
                  @fragment fn fs_main() -> @location(0) vec4<f32> {
                    return textureSample(t, s, vec2<f32>(0.5, 0.5));
                  }
                `,
              });
              const quadPipe = device.createRenderPipeline({
                layout: "auto",
                vertex: { module: quadShader, entryPoint: "vs_main" },
                fragment: { module: quadShader, entryPoint: "fs_main", targets: [{ format: "rgba8unorm" }] },
              });
              const quadBg = device.createBindGroup({
                layout: quadPipe.getBindGroupLayout(0),
                entries: [
                  { binding: 0, resource: srcTex.createView() },
                  { binding: 1, resource: sampler },
                ],
              });
              const enc3 = device.createCommandEncoder();
              const rp3 = enc3.beginRenderPass({
                colorAttachments: [{
                  view: outQuad.createView(),
                  loadOp: "clear",
                  clearValue: [0, 0, 0, 1],
                  storeOp: "store",
                }],
              });
              rp3.setPipeline(quadPipe);
              rp3.setBindGroup(0, quadBg);
              rp3.draw(6);
              rp3.end();
              device.queue.submit([enc3.finish()]);
              const p3 = await readCenterPixel(outQuad, 4, 4);

              return [p1, p2, p3].join("|");
              }
              const r1 = await runRender({});
              const r2 = await runRender({ powerPreference: "software" });
              console.log(r1 + "||" + r2);
            })();
            "#,
        )
        .expect("webgpu render script executes");
    runtime
        .advance_time(1000)
        .expect("webgpu render microtasks drain");
    assert_eq!(
        runtime.logs().join("\n"),
        "0,255,0,255|255,0,0,255|10,20,200,255||0,255,0,255|255,0,0,255|10,20,200,255"
    );
}

#[cfg(feature = "webcodecs")]
#[test]
fn webcodecs_video_audio_roundtrip_and_lifecycle() {
    let document = Document::parse("<p id='status'></p>").expect("document");
    let mut runtime = ScriptRuntime::new(Rc::new(RefCell::new(document)));
    runtime
        .execute(
            r#"
            (async () => {
              const out = [];
              const veSup = await VideoEncoder.isConfigSupported({ codec: "avc1.42e01e", width: 4, height: 2 });
              const veBad = await VideoEncoder.isConfigSupported({ codec: "bogus", width: 4, height: 2 });
              const vdSup = await VideoDecoder.isConfigSupported({ codec: "avc1.42e01e", codedWidth: 4, codedHeight: 2 });
              const aeSup = await AudioEncoder.isConfigSupported({ codec: "opus", sampleRate: 48000, numberOfChannels: 2 });
              const adSup = await AudioDecoder.isConfigSupported({ codec: "opus", sampleRate: 48000, numberOfChannels: 2 });
              out.push([veSup.supported, veBad.supported, vdSup.supported, aeSup.supported, adSup.supported].join(","));

              // video encode -> decode round-trip
              const srcPixels = new Uint8Array([
                255, 10, 20, 255,   30, 240, 40, 255,   50, 60, 230, 255,   200, 150, 100, 255,
                11, 22, 33, 255,    44, 55, 66, 255,    77, 88, 99, 255,    110, 120, 130, 255,
              ]);
              const frame = new VideoFrame(srcPixels, {
                format: "RGBA",
                codedWidth: 4,
                codedHeight: 2,
                timestamp: 1000,
                duration: 33333,
              });
              const cloneFrame = frame.clone();
              const bgraOut = new Uint8Array(frame.allocationSize());
              const layout = await frame.copyTo(bgraOut, { format: "BGRA" });
              const bgraOk = bgraOut[0] === 20 && bgraOut[1] === 10 && bgraOut[2] === 255 && layout[0].stride === 16;

              const encodedChunks = [];
              let decConfig = null;
              const errors = [];
              const venc = new VideoEncoder({
                output(chunk, meta) {
                  encodedChunks.push(chunk);
                  if (meta && meta.decoderConfig) decConfig = meta.decoderConfig;
                },
                error(err) {
                  errors.push(err.name);
                },
              });
              const st0 = venc.state;
              venc.configure({ codec: "avc1.42e01e", width: 4, height: 2, bitrate: 200000, framerate: 30 });
              const st1 = venc.state;
              venc.encode(frame, { keyFrame: true });
              venc.encode(cloneFrame, { keyFrame: false });
              frame.close();
              cloneFrame.close();
              let closedCloneErr = "";
              try { frame.clone(); } catch (e) { closedCloneErr = e.name; }
              await venc.flush();
              venc.reset();
              const stReset = venc.state;
              venc.close();
              const stClosed = venc.state;

              // copy encoded chunk bytes and round-trip through constructor
              const copied = new Uint8Array(encodedChunks[0].byteLength);
              encodedChunks[0].copyTo(copied);
              const rebuiltChunk = new EncodedVideoChunk({
                type: encodedChunks[0].type,
                timestamp: encodedChunks[0].timestamp,
                duration: encodedChunks[0].duration,
                data: copied,
              });

              const decodedFrames = [];
              const vdec = new VideoDecoder({
                output(f) { decodedFrames.push(f); },
                error(e) { errors.push(e.name); },
              });
              vdec.configure(decConfig);
              vdec.decode(rebuiltChunk);
              vdec.decode(encodedChunks[1]);
              await vdec.flush();
              const decBuf = new Uint8Array(decodedFrames[0].allocationSize());
              await decodedFrames[0].copyTo(decBuf);
              let pxMatch = decBuf.length === srcPixels.length;
              for (let i = 0; i < srcPixels.length; i++) {
                if (decBuf[i] !== srcPixels[i]) pxMatch = false;
              }
              const vSummary = [
                bgraOk,
                st0,
                st1,
                stReset,
                stClosed,
                closedCloneErr,
                encodedChunks.length,
                encodedChunks[0].type,
                encodedChunks[1].type,
                decodedFrames.length,
                decodedFrames[0].timestamp,
                decodedFrames[0].duration,
                pxMatch,
              ].join(":");
              decodedFrames.forEach((f) => f.close());
              vdec.close();
              out.push(vSummary);

              // audio encode -> decode round-trip
              const pcm = new Float32Array([0.25, -0.25, 0.5, -0.5, 0.75, -0.75, 1.0, -1.0]);
              const audioIn = new AudioData({
                format: "f32",
                sampleRate: 48000,
                numberOfFrames: 4,
                numberOfChannels: 2,
                timestamp: 5000,
                data: pcm,
              });
              const audioCopy = new Float32Array(8);
              audioIn.copyTo(audioCopy, { planeIndex: 0 });
              const audioChunks = [];
              let aDecCfg = null;
              const aenc = new AudioEncoder({
                output(chunk, meta) {
                  audioChunks.push(chunk);
                  if (meta && meta.decoderConfig) aDecCfg = meta.decoderConfig;
                },
                error(e) { errors.push(e.name); },
              });
              aenc.configure({ codec: "opus", sampleRate: 48000, numberOfChannels: 2, bitrate: 64000 });
              aenc.encode(audioIn);
              audioIn.close();
              await aenc.flush();
              aenc.close();

              const decodedAudio = [];
              const adec = new AudioDecoder({
                output(d) { decodedAudio.push(d); },
                error(e) { errors.push(e.name); },
              });
              adec.configure(aDecCfg);
              adec.decode(audioChunks[0]);
              await adec.flush();
              const outPcm = new Float32Array(8);
              decodedAudio[0].copyTo(outPcm, { planeIndex: 0 });
              let pcmMatch = true;
              for (let i = 0; i < pcm.length; i++) {
                if (outPcm[i] !== pcm[i] || audioCopy[i] !== pcm[i]) pcmMatch = false;
              }
              out.push([
                audioChunks.length,
                decodedAudio.length,
                decodedAudio[0].sampleRate,
                decodedAudio[0].numberOfChannels,
                decodedAudio[0].numberOfFrames,
                decodedAudio[0].timestamp,
                pcmMatch,
                errors.length,
              ].join(":"));
              decodedAudio.forEach((d) => d.close());
              adec.close();

              console.log(out.join("|"));
            })();
            "#,
        )
        .expect("webcodecs roundtrip executes");
    wait_for_logs(&mut runtime, 1);
    assert_eq!(
        runtime.logs().join("\n"),
        "true,false,true,true,true|true:unconfigured:configured:unconfigured:closed:InvalidStateError:2:key:delta:2:1000:33333:true|1:1:48000:2:4:5000:true:0"
    );
}

// codec output comes from worker threads, so the clock has to run beside them
#[cfg(feature = "webcodecs")]
fn wait_for_logs(runtime: &mut ScriptRuntime, count: usize) {
    for _ in 0..1000 {
        runtime.advance_time(10).expect("tasks run");
        if runtime.logs().len() >= count {
            return;
        }
        std::thread::sleep(std::time::Duration::from_millis(2));
    }
}

#[cfg(feature = "webcodecs")]
#[test]
fn webcodecs_output_arrives_without_a_flush_and_resets_reject_pending_ones() {
    let document = Document::parse("<p></p>").expect("document");
    let mut runtime = ScriptRuntime::new(Rc::new(RefCell::new(document)));
    runtime
        .execute(
            r#"
            globalThis.frame = (time) => new VideoFrame(new Uint8Array(4 * 2 * 4), {
              format: "RGBA", codedWidth: 4, codedHeight: 2, timestamp: time });
            globalThis.config = { codec: "avc1.42e01e", width: 4, height: 2 };
            globalThis.encoder = (output, error) => new VideoEncoder({
              output, error: error || ((e) => console.log("error", e.name)) });

            globalThis.seen = [];
            globalThis.dequeued = 0;
            globalThis.live = encoder((chunk) => {
              seen.push(chunk.timestamp);
              Promise.resolve().then(() => {
                seen.push("m" + chunk.timestamp);
                if (seen.length === 40) console.log(seen.slice(0, 4).join(), dequeued > 0);
              });
            });
            live.addEventListener("dequeue", (e) => {
              if (e.isTrusted && e.target === live) dequeued++;
            });
            live.configure(config);
            for (let i = 0; i < 20; i++) { const f = frame(i); live.encode(f); f.close(); }
            console.log(live instanceof EventTarget, live.ondequeue, live.encodeQueueSize);
            "#,
        )
        .expect("script runs");
    wait_for_logs(&mut runtime, 2);
    runtime.advance_time(100).expect("tasks run");
    runtime
        .execute("console.log('later', seen.length, live.encodeQueueSize)")
        .expect("script runs");
    assert_eq!(
        runtime.logs(),
        ["true null 20", "0,m0,1,m1 true", "later 40 0"]
    );

    let start = runtime.logs().len();
    runtime
        .execute(
            r#"
            (async () => {
              const outputs = [];
              const reset = encoder((chunk) => outputs.push(chunk.timestamp));
              reset.configure(config);
              reset.encode(frame(1));
              const flushed = reset.flush();
              reset.reset();
              const outcome = await flushed.then(() => "flushed", (e) => e.name);
              console.log(outcome, reset.state, reset.encodeQueueSize, outputs.length);

              const closing = encoder((chunk) => { outputs.push(chunk.timestamp); closing.close(); });
              closing.configure(config);
              for (let i = 0; i < 5; i++) closing.encode(frame(10 + i));
              const ended = await closing.flush().then(() => "flushed", (e) => e.name);
              console.log(ended, outputs.join(), closing.state);
              console.log(await closing.flush().catch((e) => e.name));

              const failing = encoder(() => {}, (e) => console.log("failed", e.name, failing.state));
              failing.configure({ ...config, codec: "avc9.nothing" });
              console.log("configured", failing.state);
              console.log(await failing.flush().catch((e) => e.name));
              const refused = async (changes) =>
                (await VideoEncoder.isConfigSupported(changes && { ...config, ...changes }).catch((e) => e)).name;
              console.log(await refused(null), await refused({ codec: "" }), await refused({ width: 0 }),
                await refused({ latencyMode: "slow" }));
              const { supported, config: read } = await VideoEncoder.isConfigSupported({ ...config, extra: 1 });
              console.log(supported, JSON.stringify(read));
            })();
            "#,
        )
        .expect("script runs");
    wait_for_logs(&mut runtime, start + 8);
    assert_eq!(
        runtime.logs()[start..],
        [
            "AbortError unconfigured 0 0",
            "AbortError 10 closed",
            "InvalidStateError",
            "configured configured",
            "failed NotSupportedError closed",
            "NotSupportedError",
            "TypeError TypeError TypeError TypeError",
            r#"true {"alpha":"discard","bitrateMode":"variable","codec":"avc1.42e01e","contentHint":"","hardwareAcceleration":"no-preference","height":2,"latencyMode":"quality","width":4}"#,
        ]
    );
}

#[cfg(feature = "webcodecs")]
#[test]
fn webcodecs_image_decoder_bmp_and_animated_gif() {
    // 2-frame 2x1 gif89a: frame 0 red (100ms), frame 1 blue (200ms), netscape loop 3 (4 plays)
    let mut gif = Vec::new();
    gif.extend_from_slice(b"GIF89a");
    gif.extend_from_slice(&2u16.to_le_bytes());
    gif.extend_from_slice(&1u16.to_le_bytes());
    gif.push(0x80);
    gif.push(0);
    gif.push(0);
    gif.extend_from_slice(&[255, 0, 0, 0, 0, 255]);
    gif.extend_from_slice(&[0x21, 0xFF, 0x0B]);
    gif.extend_from_slice(b"NETSCAPE2.0");
    gif.extend_from_slice(&[0x03, 0x01, 0x03, 0x00, 0x00]);
    gif.extend_from_slice(&[0x21, 0xF9, 0x04, 0x08, 10, 0, 0, 0]);
    gif.extend_from_slice(&[0x2C, 0, 0, 0, 0, 2, 0, 1, 0, 0x00]);
    gif.extend_from_slice(&[2, 2, 0x04, 0x14, 0x00]);
    gif.extend_from_slice(&[0x21, 0xF9, 0x04, 0x04, 20, 0, 0, 0]);
    gif.extend_from_slice(&[0x2C, 0, 0, 0, 0, 2, 0, 1, 0, 0x00]);
    gif.extend_from_slice(&[2, 2, 0x4C, 0x14, 0x00]);
    gif.push(0x3B);
    let gif_csv = gif
        .iter()
        .map(|b| b.to_string())
        .collect::<Vec<_>>()
        .join(",");

    let document = Document::parse("<p id='status'></p>").expect("document");
    let mut runtime = ScriptRuntime::new(Rc::new(RefCell::new(document)));
    runtime
        .execute(&format!(
            r#"
            (async () => {{
              const sup = [
                await ImageDecoder.isTypeSupported("image/png"),
                await ImageDecoder.isTypeSupported("image/gif"),
                await ImageDecoder.isTypeSupported("image/webp"),
                await ImageDecoder.isTypeSupported("image/jpeg"),
                await ImageDecoder.isTypeSupported("image/bmp"),
                await ImageDecoder.isTypeSupported("image/unknown"),
              ].join(",");

              const dec = new ImageDecoder({{
                type: "image/gif",
                data: new Uint8Array([{gif_csv}]),
                preferAnimation: true,
              }});
              await dec.completed;
              await dec.tracks.ready;
              const track = dec.tracks.selectedTrack;
              const r0 = await dec.decode({{ frameIndex: 0 }});
              const r1 = await dec.decode({{ frameIndex: 1 }});
              const b0 = new Uint8Array(r0.image.allocationSize());
              const b1 = new Uint8Array(r1.image.allocationSize());
              await r0.image.copyTo(b0);
              await r1.image.copyTo(b1);
              dec.reset();
              const r0Again = await dec.decode({{ frameIndex: 0 }});
              const b0Again = new Uint8Array(r0Again.image.allocationSize());
              await r0Again.image.copyTo(b0Again);
              const meta = [
                dec.type,
                dec.complete,
                dec.tracks.length,
                track.animated,
                track.frameCount,
                track.repetitionCount,
                r0.image.timestamp + ":" + r0.image.duration,
                r1.image.timestamp + ":" + r1.image.duration,
                Array.from(b0).slice(0, 4).join(","),
                Array.from(b1).slice(0, 4).join(","),
                Array.from(b0Again).slice(0, 4).join(","),
              ].join("|");
              r0.image.close();
              r1.image.close();
              r0Again.image.close();
              dec.close();
              let afterClose = "";
              try {{ await dec.decode(); }} catch (e) {{ afterClose = e.name; }}
              console.log(sup + "||" + meta + "||" + afterClose);
            }})();
            "#
        ))
        .expect("image decoder script executes");
    runtime
        .advance_time(1000)
        .expect("image decoder microtasks drain");
    assert_eq!(
        runtime.logs().join("\n"),
        "true,true,true,true,true,false||image/gif|true|1|true|2|4|0:100000|100000:200000|255,0,0,255|0,0,255,255|255,0,0,255||InvalidStateError"
    );
}

#[test]
fn window_print_events_host_handler_and_reentrancy() {
    let document = Document::parse("<p id='status'></p>").expect("document");
    let mut runtime = ScriptRuntime::new(Rc::new(RefCell::new(document)));
    let events = Rc::new(RefCell::new(Vec::<String>::new()));
    let events_cb = events.clone();
    runtime.set_print_handler(Some(Rc::new(move || {
        events_cb.borrow_mut().push("host".to_string());
    })));
    runtime
        .execute(
            r#"
            const log = [];
            log.push("init:" + (window.onbeforeprint === null) + ":" + (window.onafterprint === null));
            window.onbeforeprint = () => {
              log.push("onbefore");
              // reentrant call must be ignored
              window.print();
            };
            window.addEventListener("beforeprint", () => log.push("listen-before"));
            window.onafterprint = () => log.push("onafter");
            window.addEventListener("afterprint", () => log.push("listen-after"));
            window.print();
            print();
            // shadowing var print keeps test262 prelude semantics intact
            var print = function (x) { log.push("shadow:" + x); };
            print("ok");
            console.log(log.join("|"));
            "#,
        )
        .expect("window.print script executes");
    assert_eq!(runtime.take_print_requests(), 2);
    assert_eq!(runtime.take_print_requests(), 0);
    assert_eq!(events.borrow().as_slice(), &["host", "host"]);
    assert_eq!(
        runtime.logs().join("\n"),
        "init:true:true|onbefore|listen-before|onafter|listen-after|onbefore|listen-before|onafter|listen-after|shadow:ok"
    );
}

#[cfg(feature = "webgpu")]
#[test]
fn webgpu_cross_device_validation_and_invalid_wgsl() {
    let document = Document::parse("<p id='status'></p>").expect("document");
    let mut runtime = ScriptRuntime::new(Rc::new(RefCell::new(document)));
    runtime
        .execute(
            r#"
            (async () => {
              const adapter = await navigator.gpu.requestAdapter({ powerPreference: "software" });
              const devA = await adapter.requestDevice();
              const devB = await adapter.requestDevice();

              // both devices allocate id 1 for their first buffer; cross-device use must reject
              const bufA = devA.createBuffer({
                size: 16,
                usage: GPUBufferUsage.STORAGE | GPUBufferUsage.COPY_DST | GPUBufferUsage.COPY_SRC | GPUBufferUsage.VERTEX | GPUBufferUsage.INDEX | GPUBufferUsage.INDIRECT,
              });
              const bufB = devB.createBuffer({
                size: 16,
                usage: GPUBufferUsage.STORAGE | GPUBufferUsage.COPY_DST | GPUBufferUsage.COPY_SRC | GPUBufferUsage.VERTEX | GPUBufferUsage.INDEX | GPUBufferUsage.INDIRECT,
              });
              const readA = devA.createBuffer({ size: 16, usage: GPUBufferUsage.COPY_DST | GPUBufferUsage.MAP_READ });
              devA.queue.writeBuffer(bufA, 0, new Uint32Array([11, 22, 33, 44]));
              devB.queue.writeBuffer(bufB, 0, new Uint32Array([99, 99, 99, 99]));

              const texA = devA.createTexture({ size: [2, 2], format: "rgba8unorm", usage: GPUTextureUsage.RENDER_ATTACHMENT | GPUTextureUsage.TEXTURE_BINDING | GPUTextureUsage.COPY_DST | GPUTextureUsage.COPY_SRC });
              const texB = devB.createTexture({ size: [2, 2], format: "rgba8unorm", usage: GPUTextureUsage.RENDER_ATTACHMENT | GPUTextureUsage.TEXTURE_BINDING | GPUTextureUsage.COPY_DST | GPUTextureUsage.COPY_SRC });
              const sampB = devB.createSampler();
              const bglA = devA.createBindGroupLayout({ entries: [{ binding: 0, visibility: GPUShaderStage.COMPUTE, buffer: { type: "storage" } }] });
              const bglB = devB.createBindGroupLayout({ entries: [{ binding: 0, visibility: GPUShaderStage.COMPUTE, buffer: { type: "storage" } }] });
              const bgB = devB.createBindGroup({ layout: bglB, entries: [{ binding: 0, resource: { buffer: bufB } }] });
              const compCode = `@group(0) @binding(0) var<storage, read_write> d: array<u32>;
                @compute @workgroup_size(1) fn main(@builtin(global_invocation_id) g: vec3<u32>) { d[0] = 1u; }`;
              const modB = devB.createShaderModule({ code: compCode });
              const cpipeB = devB.createComputePipeline({ layout: "auto", compute: { module: modB, entryPoint: "main" } });
              const renderCode = `@vertex fn vs_main() -> @builtin(position) vec4<f32> { return vec4<f32>(0.0, 0.0, 0.0, 1.0); }
                @fragment fn fs_main() -> @location(0) vec4<f32> { return vec4<f32>(1.0, 0.0, 0.0, 1.0); }`;
              const rmodB = devB.createShaderModule({ code: renderCode });
              const rpipeB = devB.createRenderPipeline({ layout: "auto", vertex: { module: rmodB, entryPoint: "vs_main" }, fragment: { module: rmodB, entryPoint: "fs_main", targets: [{ format: "rgba8unorm" }] } });

              function throwsOp(fn) {
                try { fn(); return false; } catch (e) { return e.name === "OperationError"; }
              }
              async function rejectsOp(p) {
                try { await p; return false; } catch (e) { return e.name === "OperationError"; }
              }

              const out = [];
              devA.pushErrorScope("validation");
              out.push(throwsOp(() => devA.queue.writeBuffer(bufB, 0, new Uint32Array([7, 7, 7, 7]))));
              const scopeErr = await devA.popErrorScope();
              out.push(scopeErr !== null && scopeErr.name === "GPUValidationError");
              out.push(throwsOp(() => devA.queue.writeTexture({ texture: texB }, new Uint8Array(16), { bytesPerRow: 8 }, [2, 2])));
              out.push(throwsOp(() => devA.createPipelineLayout({ bindGroupLayouts: [bglB] })));
              out.push(throwsOp(() => devA.createBindGroup({ layout: bglB, entries: [] })));
              out.push(throwsOp(() => devA.createBindGroup({ layout: bglA, entries: [{ binding: 0, resource: { buffer: bufB } }] })));
              out.push(throwsOp(() => devA.createBindGroup({ layout: bglA, entries: [{ binding: 0, resource: texB.createView() }] })));
              out.push(throwsOp(() => devA.createBindGroup({ layout: bglA, entries: [{ binding: 0, resource: sampB }] })));
              out.push(throwsOp(() => devA.createComputePipeline({ layout: "auto", compute: { module: modB, entryPoint: "main" } })));
              out.push(await rejectsOp(devA.createComputePipelineAsync({ layout: "auto", compute: { module: modB, entryPoint: "main" } })));
              out.push(throwsOp(() => devA.createRenderPipeline({ layout: "auto", vertex: { module: rmodB, entryPoint: "vs_main" }, fragment: { module: rmodB, entryPoint: "fs_main", targets: [{ format: "rgba8unorm" }] } })));
              out.push(await rejectsOp(devA.createRenderPipelineAsync({ layout: "auto", vertex: { module: rmodB, entryPoint: "vs_main" }, fragment: { module: rmodB, entryPoint: "fs_main", targets: [{ format: "rgba8unorm" }] } })));

              const encA = devA.createCommandEncoder();
              out.push(throwsOp(() => encA.copyBufferToBuffer(bufA, 0, bufB, 0, 16)));
              out.push(throwsOp(() => encA.copyTextureToBuffer({ texture: texB }, { buffer: readA, bytesPerRow: 8 }, [2, 2])));
              out.push(throwsOp(() => encA.copyBufferToTexture({ buffer: bufB, bytesPerRow: 8 }, { texture: texA }, [2, 2])));
              out.push(throwsOp(() => encA.beginRenderPass({ colorAttachments: [{ view: texB.createView(), loadOp: "clear", clearValue: [0,0,0,1], storeOp: "store" }] })));

              const cpA = encA.beginComputePass();
              out.push(throwsOp(() => cpA.setPipeline(cpipeB)));
              out.push(throwsOp(() => cpA.setBindGroup(0, bgB)));
              out.push(throwsOp(() => cpA.dispatchWorkgroupsIndirect(bufB, 0)));
              cpA.end();

              const rpA = encA.beginRenderPass({ colorAttachments: [{ view: texA.createView(), loadOp: "clear", clearValue: [0,0,0,1], storeOp: "store" }] });
              out.push(throwsOp(() => rpA.setPipeline(rpipeB)));
              out.push(throwsOp(() => rpA.setBindGroup(0, bgB)));
              out.push(throwsOp(() => rpA.setVertexBuffer(0, bufB)));
              out.push(throwsOp(() => rpA.setIndexBuffer(bufB, "uint16")));
              out.push(throwsOp(() => rpA.drawIndirect(bufB, 0)));
              rpA.end();

              // confirm devA buffer id 1 remained untouched
              encA.copyBufferToBuffer(bufA, 0, readA, 0, 16);
              devA.queue.submit([encA.finish()]);
              await readA.mapAsync(GPUMapMode.READ);
              const vals = Array.from(new Uint32Array(readA.getMappedRange())).join(",");
              readA.unmap();
              out.push(vals);

              // invalid render wgsl containing old substring triggers must fail compilation
              const badComment = devA.createShaderModule({ code: "// @vertex @fragment textureSample @location(0) @location(1)" });
              const badSyntax = devA.createShaderModule({
                code: `@vertex fn vs(@location(0) p: vec3<f32>, @location(1) c: vec4<f32>) -> @builtin(position) vec4<f32> { return 1 + ; }
                  @fragment fn fs() -> @location(0) vec4<f32> { return textureSample(t, s, vec2<f32>(0.5, 0.5)); }`,
              });
              const info1 = await badComment.getCompilationInfo();
              const info2 = await badSyntax.getCompilationInfo();
              out.push(info1.messages.length > 0 && info1.messages[0].type === "error");
              out.push(info2.messages.length > 0 && info2.messages[0].type === "error");
              out.push(throwsOp(() => devA.createRenderPipeline({ layout: "auto", vertex: { module: badComment, entryPoint: "vs" }, fragment: { module: badComment, entryPoint: "fs", targets: [{ format: "rgba8unorm" }] } })));
              out.push(await rejectsOp(devA.createRenderPipelineAsync({ layout: "auto", vertex: { module: badSyntax, entryPoint: "vs" }, fragment: { module: badSyntax, entryPoint: "fs", targets: [{ format: "rgba8unorm" }] } })));

              // webcodecs s16 checked_mul overflow guard
              let s16Range = false;
              try {
                new AudioData({ format: "s16", sampleRate: 48000, numberOfFrames: 20000000, numberOfChannels: 2, timestamp: 0, data: new Uint8Array(8) });
              } catch (e) { s16Range = e.name === "RangeError"; }
              out.push(s16Range);

              console.log(out.join("|"));
            })();
            "#,
        )
        .expect("cross-device script executes");
    runtime.advance_time(1000).expect("microtasks drain");
    assert_eq!(
        runtime.logs().join("\n"),
        "true|true|true|true|true|true|true|true|true|true|true|true|true|true|true|true|true|true|true|true|true|true|true|true|11,22,33,44|true|true|true|true|true"
    );
}

#[cfg(feature = "webgpu")]
#[test]
fn webgpu_canvas_context_configure_render_present_and_unconfigure() {
    let document = Document::parse(
        r#"<canvas id="gpu" width="4" height="4"></canvas><canvas id="c2d" width="4" height="4"></canvas>"#,
    )
    .expect("document");
    let mut runtime = ScriptRuntime::new(Rc::new(RefCell::new(document)));
    runtime
        .execute(
            r#"
            (async () => {
              const gpuCanvas = document.getElementById("gpu");
              const c2dCanvas = document.getElementById("c2d");
              const ctx = gpuCanvas.getContext("webgpu");
              const c2d = c2dCanvas.getContext("2d");
              const out = [
                ctx instanceof GPUCanvasContext,
                ctx.canvas === gpuCanvas,
                gpuCanvas.getContext("webgpu") === ctx,
                gpuCanvas.getContext("2d") === null,
                gpuCanvas.getContext("webgl") === null,
                c2dCanvas.getContext("webgpu") === null,
                ctx.getConfiguration() === null,
              ];
              let uncfgErr = "";
              try { ctx.getCurrentTexture(); } catch (e) { uncfgErr = e.name; }
              out.push(uncfgErr);

              async function renderOn(opts) {
                const adapter = await navigator.gpu.requestAdapter(opts);
                const device = await adapter.requestDevice();
                const fmt = navigator.gpu.getPreferredCanvasFormat();
                ctx.configure({ device, format: fmt, alphaMode: "opaque" });
                const cfg = ctx.getConfiguration();
                const tex = ctx.getCurrentTexture();
                const sameTex = ctx.getCurrentTexture() === tex;
                const enc = device.createCommandEncoder();
                const rp = enc.beginRenderPass({
                  colorAttachments: [{
                    view: tex.createView(),
                    loadOp: "clear",
                    clearValue: { r: 0.0, g: 1.0, b: 0.0, a: 0.5 },
                    storeOp: "store",
                  }],
                });
                rp.end();
                device.queue.submit([enc.finish()]);
                c2d.clearRect(0, 0, 4, 4);
                c2d.drawImage(gpuCanvas, 0, 0);
                const px = Array.from(c2d.getImageData(2, 2, 1, 1).data).join(",");

                // offscreen canvas webgpu + transferToImageBitmap
                const oc = new OffscreenCanvas(4, 4);
                const octx = oc.getContext("webgpu");
                octx.configure({ device, format: "rgba8unorm", alphaMode: "opaque" });
                const oenc = device.createCommandEncoder();
                const orp = oenc.beginRenderPass({
                  colorAttachments: [{
                    view: octx.getCurrentTexture().createView(),
                    loadOp: "clear",
                    clearValue: [0, 0, 1, 1],
                    storeOp: "store",
                  }],
                });
                orp.end();
                device.queue.submit([oenc.finish()]);
                const bmp = oc.transferToImageBitmap();
                c2d.drawImage(bmp, 0, 0);
                const opx = Array.from(c2d.getImageData(1, 1, 1, 1).data).join(",");
                bmp.close();

                return [cfg.format === fmt, cfg.device === device, sameTex, px, opx].join(":");
              }

              out.push(await renderOn({}));
              out.push(await renderOn({ powerPreference: "software" }));
              ctx.unconfigure();
              let afterUncfg = "";
              try { ctx.getCurrentTexture(); } catch (e) { afterUncfg = e.name; }
              out.push(ctx.getConfiguration() === null, afterUncfg);
              console.log(out.join("|"));
            })();
            "#,
        )
        .expect("webgpu canvas context script executes");
    runtime.advance_time(1000).expect("microtasks drain");
    assert_eq!(
        runtime.logs().join("\n"),
        "true|true|true|true|true|true|true|InvalidStateError|true:true:true:0,255,0,255:0,0,255,255|true:true:true:0,255,0,255:0,0,255,255|true|InvalidStateError"
    );
}

#[test]
fn abort_signal_any_timeout_edge_cases_and_guard_listeners() {
    let document = Document::parse("<p id='status'></p>").expect("document");
    let mut runtime = ScriptRuntime::new(Rc::new(RefCell::new(document)));
    runtime
        .execute(
            r#"
            const out = [];
            function errName(fn) { try { fn(); return "ok"; } catch (e) { return e.name; } }
            out.push(errName(() => AbortSignal.timeout()));
            out.push(errName(() => AbortSignal.timeout(-1)));
            out.push(errName(() => AbortSignal.timeout(NaN)));
            out.push(errName(() => AbortSignal.timeout(Infinity)));
            out.push(errName(() => AbortSignal.any()));

            // validation must check every element even after an already-aborted signal
            const already = AbortSignal.abort(undefined);
            out.push(already.reason.name);
            out.push(errName(() => AbortSignal.any([already, 42])));
            const live = new AbortController();
            out.push(errName(() => AbortSignal.any([live.signal, "bad"])));

            // abort(undefined) uses AbortError, not undefined
            const c1 = new AbortController();
            const c2 = new AbortController();
            const joined = AbortSignal.any([c1.signal, c2.signal, c1.signal]);
            let heard = 0;
            joined.addEventListener("abort", () => heard++);
            c1.abort(undefined);
            c2.abort("later");
            out.push(joined.aborted, joined.reason.name, heard);

            // option { signal } guard detaches listener on AbortSignal
            const target = new AbortController();
            const guard = new AbortController();
            let guardedCalls = 0;
            target.signal.addEventListener("abort", () => guardedCalls++, { signal: guard.signal });
            guard.abort();
            target.abort();
            out.push(guardedCalls);

            // race abort signal any against abort signal timeout with valueOf()
            const raceCtrl = new AbortController();
            const timed = AbortSignal.timeout({ valueOf: () => 15 });
            const raced = AbortSignal.any([timed, raceCtrl.signal]);
            raced.addEventListener("abort", () => {
              console.log("raced:" + raced.reason.name);
            });
            console.log(out.join("|"));
            "#,
        )
        .expect("abort signal script executes");
    runtime.advance_time(14).expect("before timeout");
    assert_eq!(runtime.logs().len(), 1);
    runtime.advance_time(2).expect("after timeout");
    assert_eq!(
        runtime.logs().join("\n"),
        "TypeError|TypeError|TypeError|TypeError|TypeError|AbortError|TypeError|TypeError|true|AbortError|1|0\nraced:TimeoutError"
    );
}

#[cfg(feature = "webcodecs")]
#[test]
fn image_bitmap_crop_options_video_frame_and_worker_offscreen_transfer() {
    let mut bundle = ResourceBundle::default();
    bundle
        .insert(
            "/paint-worker.js",
            "application/javascript",
            br##"
        const oc = new OffscreenCanvas(4, 4);
        const ctx = oc.getContext("2d");
        ctx.fillStyle = "#ff0000";
        ctx.fillRect(0, 0, 2, 2);
        ctx.fillStyle = "#0000ff";
        ctx.fillRect(2, 2, 2, 2);
        const bmp = oc.transferToImageBitmap();
        const before = bmp instanceof ImageBitmap && bmp.width === 4 && bmp.height === 4;
        self.postMessage({ bmp, before }, [bmp]);
        const afterDetached = bmp.width === 0 && bmp.height === 0;
        self.postMessage({ detached: afterDetached });
        "##
            .to_vec(),
        )
        .expect("insert worker");
    let document =
        Document::parse(r#"<canvas id="out" width="4" height="4"></canvas>"#).expect("doc");
    let mut runtime = ScriptRuntime::with_resources(
        Rc::new(RefCell::new(document)),
        bundle,
        AppUrl::parse(&format!("{APP_ORIGIN}/index.html")).expect("index"),
    );
    runtime
        .execute(
            r#"
            (async () => {
              const log = [];
              // 2x2 ImageData: top row red/green, bottom row blue/white
              const data = new ImageData(new Uint8ClampedArray([
                255,0,0,255,   0,255,0,255,
                0,0,255,255,   255,255,255,255,
              ]), 2, 2);
              const bmp = await createImageBitmap(data, 0, 0, 2, 2, {
                imageOrientation: "flipY",
                resizeWidth: 4,
                resizeHeight: 4,
                resizeQuality: "pixelated",
              });
              const c = document.getElementById("out").getContext("2d");
              c.drawImage(bmp, 0, 0);
              const tl = Array.from(c.getImageData(0, 0, 1, 1).data).join(",");
              const br = Array.from(c.getImageData(3, 3, 1, 1).data).join(",");
              const copy = await createImageBitmap(bmp);
              const copyOk = copy.width === 4 && copy.height === 4;
              bmp.close();
              const closedDims = bmp.width === 0 && bmp.height === 0;
              let closedDrawErr = "";
              try { c.drawImage(bmp, 0, 0); } catch (e) { closedDrawErr = e.name; }
              let badCropErr = "";
              try { await createImageBitmap(data, 0, 0, 0, 2); } catch (e) { badCropErr = e.name; }
              copy.close();

              // createImageBitmap from WebCodecs VideoFrame
              const vf = new VideoFrame(new Uint8Array([10, 200, 30, 255]), {
                format: "RGBA",
                codedWidth: 1,
                codedHeight: 1,
                timestamp: 0,
              });
              const vbmp = await createImageBitmap(vf);
              c.clearRect(0, 0, 4, 4);
              c.drawImage(vbmp, 0, 0);
              const vpx = Array.from(c.getImageData(0, 0, 1, 1).data).join(",");
              vf.close();
              vbmp.close();

              log.push(tl, br, copyOk, closedDims, closedDrawErr, badCropErr, vpx);
              console.log("local:" + log.join("|"));

              const w = new Worker("/paint-worker.js");
              const wlog = [];
              w.onmessage = (e) => {
                if (e.data.bmp) {
                  const wb = e.data.bmp;
                  c.clearRect(0, 0, 4, 4);
                  c.drawImage(wb, 0, 0);
                  const wtl = Array.from(c.getImageData(0, 0, 1, 1).data).join(",");
                  const wbr = Array.from(c.getImageData(3, 3, 1, 1).data).join(",");
                  wlog.push(e.data.before, wb instanceof ImageBitmap, wb.width, wtl, wbr);
                  wb.close();
                } else {
                  wlog.push(e.data.detached);
                  console.log("worker:" + wlog.join("|"));
                  w.terminate();
                }
              };
            })();
            "#,
        )
        .expect("image bitmap and worker script executes");
    for _ in 0..2000 {
        runtime.advance_time(1).expect("pump");
        if runtime.logs().len() >= 2 {
            break;
        }
        std::thread::sleep(std::time::Duration::from_millis(1));
    }
    assert_eq!(
        runtime.logs().join("\n"),
        "local:0,0,255,255|0,255,0,255|true|true|InvalidStateError|RangeError|10,200,30,255\nworker:true|true|4|255,0,0,255|0,0,255,255|true"
    );
}

#[cfg(feature = "media")]
#[test]
fn web_audio_dsp_nodes_and_audio_worklet_end_to_end() {
    use ceri_engine::{AudioDevice, AudioOutput, AudioRender};

    #[derive(Default)]
    struct Pulled(RefCell<Vec<AudioRender>>);
    struct Opened(u32);
    impl AudioOutput for Opened {
        fn sample_rate(&self) -> u32 {
            self.0
        }
    }
    impl AudioDevice for Pulled {
        fn open(
            &self,
            sample_rate: Option<u32>,
            render: AudioRender,
        ) -> Result<Box<dyn AudioOutput>, String> {
            self.0.borrow_mut().push(render);
            Ok(Box::new(Opened(sample_rate.unwrap_or(48_000))))
        }
    }

    let device = Rc::new(Pulled::default());
    let document = Document::parse("<p id='status'></p>").expect("document");
    let mut runtime = ScriptRuntime::new(Rc::new(RefCell::new(document)));
    runtime.set_audio_device(Some(device.clone()));
    runtime
        .execute(
            r#"
            (async () => {
              // 1. BiquadFilterNode + frequency response + DelayNode + StereoPannerNode + AnalyserNode
              const ctx1 = new AudioContext({ sampleRate: 48000 });
              const bq = ctx1.createBiquadFilter();
              bq.type = "lowpass";
              bq.frequency.setValueAtTime(500, 0);
              const freqs = new Float32Array([50, 20000]);
              const mag = new Float32Array(2);
              const phase = new Float32Array(2);
              bq.getFrequencyResponse(freqs, mag, phase);

              const buf1 = ctx1.createBuffer(1, 256, 48000);
              const ch1 = buf1.getChannelData(0);
              for (let i = 0; i < 256; i++) ch1[i] = i % 2 === 0 ? 1.0 : -1.0;
              const src1 = ctx1.createBufferSource();
              src1.buffer = buf1;
              const pan = new StereoPannerNode(ctx1, { pan: 1.0 });
              const delay = ctx1.createDelay(0.5);
              delay.delayTime.value = 16 / 48000;
              const analyser = ctx1.createAnalyser();
              analyser.fftSize = 128;
              src1.connect(bq).connect(delay).connect(pan).connect(analyser).connect(ctx1.destination);
              src1.start(0);

              // 2. DynamicsCompressorNode
              const ctx2 = new AudioContext({ sampleRate: 48000 });
              const buf2 = ctx2.createBuffer(1, 256, 48000);
              buf2.getChannelData(0).fill(1.0);
              const src2 = ctx2.createBufferSource();
              src2.buffer = buf2;
              const comp = ctx2.createDynamicsCompressor();
              comp.threshold.value = -24;
              comp.ratio.value = 12;
              comp.attack.value = 0.001;
              src2.connect(comp).connect(ctx2.destination);
              src2.start(0);

              // 3. AudioWorklet + AudioWorkletNode + port messaging + parameterDescriptors
              const ctx3 = new AudioContext({ sampleRate: 48000 });
              const workletCode = `
                class ScaleBiasProcessor extends AudioWorkletProcessor {
                  static get parameterDescriptors() {
                    return [{ name: "bias", defaultValue: 0.25, minValue: -1, maxValue: 1 }];
                  }
                  constructor(options) {
                    super();
                    this.scale = (options && options.processorOptions && options.processorOptions.scale) || 1;
                    this.sent = false;
                    this.port.onmessage = (e) => {
                      if (e.data && typeof e.data.scale === "number") this.scale = e.data.scale;
                      this.port.postMessage({ ack: this.scale });
                    };
                  }
                  process(inputs, outputs, parameters) {
                    const out = outputs[0];
                    const inp = inputs[0];
                    const bias = parameters.bias[0];
                    for (let ch = 0; ch < out.length; ch++) {
                      const dst = out[ch];
                      const src = inp && inp[ch];
                      for (let i = 0; i < dst.length; i++) {
                        dst[i] = (src ? src[i] : 0) * this.scale + bias;
                      }
                    }
                    if (!this.sent) {
                      this.sent = true;
                      this.port.postMessage({ processed: out[0].length });
                    }
                    return true;
                  }
                }
                registerProcessor("scale-bias", ScaleBiasProcessor);
              `;
              await ctx3.audioWorklet.addModule("data:application/javascript," + encodeURIComponent(workletCode));
              const wn = new AudioWorkletNode(ctx3, "scale-bias", {
                processorOptions: { scale: 0.5 },
                parameterData: { bias: 0.25 },
              });
              globalThis.workletMsgs = [];
              wn.port.onmessage = (e) => globalThis.workletMsgs.push(JSON.stringify(e.data));
              wn.port.postMessage({ scale: 0.5 });
              const buf3 = ctx3.createBuffer(1, 256, 48000);
              buf3.getChannelData(0).fill(1.0);
              const src3 = ctx3.createBufferSource();
              src3.buffer = buf3;
              src3.connect(wn).connect(ctx3.destination);
              src3.start(0);

              globalThis.audioRefs = { ctx1, ctx2, ctx3, analyser, comp, wn, mag0: mag[0], mag1: mag[1] };
            })();
            "#,
        )
        .expect("audio setup runs");
    runtime.advance_time(10).expect("audio promises settle");

    let renders = device.0.borrow().clone();
    assert_eq!(renders.len(), 3, "three AudioContexts should open devices");

    let mut out1 = vec![0.0f32; 256 * 2];
    renders[0].render(&mut out1, 2);
    // first 16 frames delayed to silence; hard-right pan keeps left channel near 0
    assert!(out1[..32].iter().all(|&s| s.abs() < 1e-6));
    let left_peak = out1
        .iter()
        .step_by(2)
        .map(|s| s.abs())
        .fold(0.0f32, f32::max);
    let right_peak = out1
        .iter()
        .skip(1)
        .step_by(2)
        .map(|s| s.abs())
        .fold(0.0f32, f32::max);
    assert!(left_peak < 1e-4, "left channel should be muted when pan=1");
    assert!(
        right_peak > 0.0 && right_peak < 0.2,
        "lowpass should attenuate Nyquist"
    );

    let mut out2 = vec![0.0f32; 256 * 2];
    renders[1].render(&mut out2, 2);
    assert!(
        out2[out2.len() - 1].abs() < 0.5,
        "compressor should attenuate full-scale signal"
    );

    let mut out3 = vec![0.0f32; 128 * 2];
    renders[2].render(&mut out3, 2);
    // 1.0 * 0.5 + 0.25 = 0.75 across the 128-frame render quantum
    assert!((out3[0] - 0.75).abs() < 1e-5, "got {}", out3[0]);
    assert!((out3[255] - 0.75).abs() < 1e-5, "got {}", out3[255]);

    runtime.pump().expect("pump audio worklet messages");
    runtime
        .execute(
            r#"
            const { ctx1, ctx2, ctx3, analyser, comp, wn, mag0, mag1 } = globalThis.audioRefs;
            const td = new Float32Array(analyser.fftSize);
            const fd = new Uint8Array(analyser.frequencyBinCount);
            analyser.getFloatTimeDomainData(td);
            analyser.getByteFrequencyData(fd);
            const anyTd = td.some(v => Math.abs(v) > 0);
            console.log([
              mag0 > 0.9,
              mag1 < 0.05,
              analyser.frequencyBinCount === 64,
              anyTd,
              fd.length === 64,
              comp.reduction < -1.0,
              wn.parameters.size === 1,
              wn.parameters.get("bias").value === 0.25,
              globalThis.workletMsgs.join(","),
            ].join("|"));
            ctx1.close();
            ctx2.close();
            ctx3.close();
            "#,
        )
        .expect("audio verification runs");
    assert_eq!(
        runtime.logs().join("\n"),
        r#"true|true|true|true|true|true|true|true|{"ack":0.5},{"processed":128}"#
    );
}

#[test]
fn fast_constant_defaults_timsort_stability_and_jit_tail_leaf_dispatch() {
    let document = Document::parse("<div id='box'></div>").expect("document");
    let mut runtime = ScriptRuntime::new(Rc::new(RefCell::new(document)));
    runtime
        .execute(
            r#"
            "use strict";
            function withDefaults(a, b = !1, c = null, d = -1, e = void 0, f = {}, g = []) {
              return [a, b, c, d, e, f, g];
            }
            const d1 = withDefaults(1);
            const d2 = withDefaults(1, undefined, 0, false, "ok");
            const freshContainers = d1[5] !== d2[5] && d1[6] !== d2[6];
            function hoistedShadow(x = 7) {
              return typeof x;
              function x() {}
            }
            function hotDefault(a, b = 10) { return a + b; }
            let defSum = 0;
            for (let i = 0; i < 60; i++) {
              defSum += hotDefault(i, i % 3 === 0 ? undefined : 1);
            }

            // cross-scope strict tail calls inside jit fast frames
            function makeTail(bias) {
              return function inner(n, acc) {
                if (n <= 0) return acc + bias;
                return step(n - 1, acc + 1);
              };
            }
            const t1 = makeTail(3);
            const t2 = makeTail(7);
            function step(n, acc) {
              return (n & 1) === 0 ? t1(n, acc) : t2(n, acc);
            }
            let tailSum = 0;
            for (let i = 0; i < 40; i++) tailSum += step(12, 0);

            // timsort stability across sorted, descending, mixed, and throwing comparators
            const items = [];
            for (let i = 0; i < 80; i++) {
              items.push({ k: (i * 17) % 9, id: i });
            }
            items.sort((a, b) => a.k - b.k);
            let stable = true;
            for (let i = 1; i < items.length; i++) {
              if (items[i - 1].k > items[i].k) stable = false;
              if (items[i - 1].k === items[i].k && items[i - 1].id > items[i].id) stable = false;
            }
            // strictly descending reversal must preserve stability on ties
            const desc = [];
            for (let i = 40; i >= 0; i--) desc.push({ k: i >> 1, id: 40 - i });
            desc.sort((a, b) => a.k - b.k);
            for (let i = 1; i < desc.length; i++) {
              if (desc[i - 1].k > desc[i].k) stable = false;
              if (desc[i - 1].k === desc[i].k && desc[i - 1].id > desc[i].id) stable = false;
            }
            // already-sorted fast path with minimal comparisons
            let cmpCount = 0;
            const sorted = Array.from({ length: 100 }, (_, i) => i);
            sorted.sort((a, b) => { cmpCount++; return a - b; });
            let sortThrew = "";
            try {
              [3, 1, 2].sort(() => { throw new RangeError("stop"); });
            } catch (e) {
              sortThrew = e.name + ":" + e.message;
            }

            // jit leaf native calls (string, array, map, dom) past ic warmup
            const el = document.getElementById("box");
            const m = new Map();
            const arr = [];
            let leafCheck = 0;
            for (let i = 0; i < 50; i++) {
              const s = ("item-" + i).slice(0, 4);
              m.set(i, s);
              arr.push(m.get(i).charCodeAt(0));
              el.setAttribute("data-i", String(i));
              if (el.getAttribute("data-i") === String(i) && arr.pop() === 105) leafCheck++;
            }

            console.log([
              withDefaults.length,
              d1[1], d1[2], d1[3], d1[4] === undefined,
              d2[1], d2[2], d2[3], d2[4],
              freshContainers,
              hoistedShadow(),
              defSum,
              tailSum,
              stable,
              cmpCount === 99,
              sortThrew,
              leafCheck,
            ].join("|"));
            "#,
        )
        .expect("wave 10 optimization regression test runs");
    assert_eq!(
        runtime.logs().join("\n"),
        "1|false||-1|true|false|0|false|ok|true|function|2010|600|true|true|RangeError:stop|50"
    );
}

#[test]
fn image_bitmap_rejects_oversized_resize_and_extreme_crop_without_panicking() {
    let document =
        Document::parse(r#"<canvas id="out" width="2" height="2"></canvas>"#).expect("doc");
    let mut runtime = ScriptRuntime::new(Rc::new(RefCell::new(document)));
    runtime
        .execute(
            r#"
            (async () => {
              const src = new ImageData(new Uint8ClampedArray([
                255,0,0,255,   0,255,0,255,
                0,0,255,255,   255,255,255,255,
              ]), 2, 2);

              async function errName(p) {
                try {
                  const b = await p;
                  b.close();
                  return "ok";
                } catch (e) {
                  return e.name;
                }
              }

              const rWide = await errName(createImageBitmap(src, { resizeWidth: 16385, resizeHeight: 1 }));
              const rArea = await errName(createImageBitmap(src, { resizeWidth: 10000, resizeHeight: 10000 }));
              const cNegMin = await errName(createImageBitmap(src, 0, 0, -1e30, 2));
              const cNegBoth = await errName(createImageBitmap(src, -1e30, 0, -1e30, -1e30));
              const cHuge = await errName(createImageBitmap(src, 0, 0, 1e9, 1e9));

              // valid negative crop rect covering [0, 2) x [0, 2) and offscreen crop
              const negOk = await createImageBitmap(src, 2, 2, -2, -2);
              const ctx = document.getElementById("out").getContext("2d");
              ctx.drawImage(negOk, 0, 0);
              const tl = Array.from(ctx.getImageData(0, 0, 1, 1).data).join(",");
              const br = Array.from(ctx.getImageData(1, 1, 1, 1).data).join(",");
              negOk.close();

              const offOk = await createImageBitmap(src, -100, -100, 2, 2);
              ctx.clearRect(0, 0, 2, 2);
              ctx.drawImage(offOk, 0, 0);
              const offPx = Array.from(ctx.getImageData(0, 0, 1, 1).data).join(",");
              const offDims = offOk.width + "x" + offOk.height;
              offOk.close();

              console.log([rWide, rArea, cNegMin, cNegBoth, cHuge, tl, br, offDims, offPx].join("|"));
            })();
            "#,
        )
        .expect("image bitmap bounds test runs");
    runtime.advance_time(10).expect("promises settle");
    assert_eq!(
        runtime.logs().join("\n"),
        "RangeError|RangeError|RangeError|RangeError|RangeError|255,0,0,255|255,255,255,255|2x2|0,0,0,0"
    );
}

#[cfg(feature = "media")]
#[test]
fn web_audio_convolver_and_waveshaper_nodes_end_to_end() {
    use ceri_engine::{AudioDevice, AudioOutput, AudioRender};

    #[derive(Default)]
    struct Pulled(RefCell<Vec<AudioRender>>);
    struct Opened(u32);
    impl AudioOutput for Opened {
        fn sample_rate(&self) -> u32 {
            self.0
        }
    }
    impl AudioDevice for Pulled {
        fn open(
            &self,
            sample_rate: Option<u32>,
            render: AudioRender,
        ) -> Result<Box<dyn AudioOutput>, String> {
            self.0.borrow_mut().push(render);
            Ok(Box::new(Opened(sample_rate.unwrap_or(48_000))))
        }
    }

    let device = Rc::new(Pulled::default());
    let document = Document::parse("<p></p>").expect("document");
    let mut runtime = ScriptRuntime::new(Rc::new(RefCell::new(document)));
    runtime.set_audio_device(Some(device.clone()));
    runtime
        .execute(
            r#"
            // 1. ConvolverNode: 2-sample delay impulse with normalize=false
            const ctx1 = new AudioContext({ sampleRate: 48000 });
            const ir = ctx1.createBuffer(1, 4, 48000);
            ir.getChannelData(0).set([0, 0, 1, 0]);
            const conv = new ConvolverNode(ctx1, { buffer: ir, disableNormalization: true });
            const src1 = ctx1.createBufferSource();
            const in1 = ctx1.createBuffer(1, 16, 48000);
            in1.getChannelData(0).set([0.5, 0.25, 0, 0]);
            src1.buffer = in1;
            src1.connect(conv).connect(ctx1.destination);
            src1.start(0);

            let badRateErr = "";
            try { conv.buffer = ctx1.createBuffer(1, 4, 44100); } catch (e) { badRateErr = e.name; }
            let badChErr = "";
            try { conv.buffer = ctx1.createBuffer(3, 4, 48000); } catch (e) { badChErr = e.name; }

            // 2. WaveShaperNode: sign-inverting + 0.5x clamp curve
            const ctx2 = new AudioContext({ sampleRate: 48000 });
            const curve = new Float32Array([0.5, 0.0, -0.5]);
            const ws = new WaveShaperNode(ctx2, { curve, oversample: "none" });
            const src2 = ctx2.createBufferSource();
            const in2 = ctx2.createBuffer(1, 16, 48000);
            in2.getChannelData(0).fill(1.0);
            src2.buffer = in2;
            src2.connect(ws).connect(ctx2.destination);
            src2.start(0);

            let badCurveErr = "";
            try { ws.curve = new Float32Array([1.0]); } catch (e) { badCurveErr = e.name; }
            let badOverErr = "";
            try { ws.oversample = "8x"; } catch (e) { badOverErr = e.name; }
            const ws2 = ctx2.createWaveShaper();
            ws2.oversample = "2x";
            const ws4 = ctx2.createWaveShaper();
            ws4.oversample = "4x";
            const conv2 = ctx1.createConvolver();

            console.log([
              conv.normalize,
              conv.buffer === ir,
              conv2.normalize,
              conv2.buffer === null,
              badRateErr,
              badChErr,
              ws.oversample,
              ws.curve.length,
              ws2.oversample,
              ws4.oversample,
              badCurveErr,
              badOverErr,
            ].join("|"));
            "#,
        )
        .expect("convolver and waveshaper script runs");

    let renders = device.0.borrow().clone();
    assert_eq!(renders.len(), 2);

    let mut out1 = vec![0.0f32; 16 * 2];
    renders[0].render(&mut out1, 2);
    // delayed by 2 frames: frames 0,1 near 0; frame 2 = 0.5; frame 3 = 0.25
    assert!(
        out1[0].abs() < 1e-4 && out1[2].abs() < 1e-4,
        "frames 0..2: {:?}",
        &out1[..8]
    );
    assert!(
        (out1[4] - 0.5).abs() < 1e-3,
        "frame 2 expected 0.5, got {}",
        out1[4]
    );
    assert!(
        (out1[6] - 0.25).abs() < 1e-3,
        "frame 3 expected 0.25, got {}",
        out1[6]
    );

    let mut out2 = vec![0.0f32; 16 * 2];
    renders[1].render(&mut out2, 2);
    // input 1.0 maps to curve[2] = -0.5
    assert!(
        (out2[0] - -0.5).abs() < 1e-4,
        "expected -0.5, got {}",
        out2[0]
    );
    assert!(
        (out2[1] - -0.5).abs() < 1e-4,
        "expected -0.5, got {}",
        out2[1]
    );

    assert_eq!(
        runtime.logs().join("\n"),
        "false|true|true|true|NotSupportedError|NotSupportedError|none|3|2x|4x|InvalidStateError|"
    );
}

#[cfg(feature = "media")]
#[test]
fn media_recorder_timeslice_pause_resume_and_demux_roundtrip() {
    use ceri_engine::{
        AudioEncoderConfig, AudioPacketEncoder, CodecCapabilityDetail, CodecCapabilityMatrix,
        EncodedChunkKind, EncodedVideoChunk, EncodedVideoPacket, MediaEncoder, VideoDecoderConfig,
        VideoEncodeOptions, VideoEncoderConfig, VideoFrame, VideoPacketEncoder,
    };

    struct Encoder;
    struct Packets(VideoEncoderConfig);
    impl MediaEncoder for Encoder {
        fn encoder_capability_matrix(&self) -> CodecCapabilityMatrix {
            let software = CodecCapabilityDetail {
                software: true,
                hardware: false,
            };
            CodecCapabilityMatrix {
                h264: software,
                vp9: software,
                opus: software,
                ..CodecCapabilityMatrix::default()
            }
        }
        fn open_video_encoder(
            &self,
            config: &VideoEncoderConfig,
        ) -> Result<Box<dyn VideoPacketEncoder>, String> {
            Ok(Box::new(Packets(config.clone())))
        }
        fn open_audio_encoder(
            &self,
            _config: &AudioEncoderConfig,
        ) -> Result<Box<dyn AudioPacketEncoder>, String> {
            Err("no sound is encoded here".to_string())
        }
    }
    impl VideoPacketEncoder for Packets {
        fn encode(
            &mut self,
            frame: &VideoFrame,
            timestamp_us: i64,
            duration_us: Option<u64>,
            options: VideoEncodeOptions,
        ) -> Result<Vec<EncodedVideoPacket>, String> {
            // the frame's first pixel behind a nal unit length
            let mut data = vec![0, 0, 0, 5, 0x65];
            data.extend_from_slice(&frame.bgra[..4]);
            let avcc = [
                1, 0x42, 0xE0, 0x1E, 0xFF, 0xE1, 0, 4, 0x67, 0x42, 0xE0, 0x1E, 1, 0, 2, 0x68, 0xCE,
            ];
            Ok(vec![EncodedVideoPacket {
                chunk: EncodedVideoChunk {
                    kind: if options.key_frame {
                        EncodedChunkKind::Key
                    } else {
                        EncodedChunkKind::Delta
                    },
                    timestamp_us,
                    duration_us,
                    data: data.into(),
                },
                decoder_config: Some(VideoDecoderConfig {
                    coded_width: Some(self.0.width),
                    coded_height: Some(self.0.height),
                    description: self
                        .0
                        .codec
                        .starts_with("avc1")
                        .then(|| avcc.to_vec().into()),
                    ..VideoDecoderConfig::new(self.0.codec.clone())
                }),
            }])
        }
        fn flush(&mut self) -> Result<Vec<EncodedVideoPacket>, String> {
            Ok(Vec::new())
        }
        fn reset(&mut self) -> Result<(), String> {
            Ok(())
        }
    }

    struct Speakers(Rc<RefCell<Vec<ceri_engine::AudioRender>>>);
    struct Output;
    impl ceri_engine::AudioOutput for Output {
        fn sample_rate(&self) -> u32 {
            48_000
        }
    }
    impl ceri_engine::AudioDevice for Speakers {
        fn open(
            &self,
            _rate: Option<u32>,
            render: ceri_engine::AudioRender,
        ) -> Result<Box<dyn ceri_engine::AudioOutput>, String> {
            self.0.borrow_mut().push(render);
            Ok(Box::new(Output))
        }
    }

    let renders = Rc::new(RefCell::new(Vec::new()));
    let document =
        Document::parse(r#"<canvas id="c" width="8" height="8"></canvas>"#).expect("doc");
    let mut runtime = ScriptRuntime::new(Rc::new(RefCell::new(document)));
    runtime.set_audio_device(Some(Rc::new(Speakers(renders.clone()))));
    runtime
        .execute("globalThis.__bare = MediaRecorder.isTypeSupported('video/webm');")
        .expect("asks before there is an encoder");
    runtime.set_media_encoder(Some(std::sync::Arc::new(Encoder)));
    runtime
        .execute(
            r##"
            const supported = [
              MediaRecorder.isTypeSupported(""),
              MediaRecorder.isTypeSupported("video/webm"),
              MediaRecorder.isTypeSupported("video/webm; codecs=vp9,opus"),
              MediaRecorder.isTypeSupported("video/mp4; codecs=avc1.42E01E"),
              MediaRecorder.isTypeSupported("audio/wav"),
              MediaRecorder.isTypeSupported("video/bogus"),
              MediaRecorder.isTypeSupported("audio/webm; codecs=vp9"),
              MediaRecorder.isTypeSupported("audio/wav; codecs=opus"),
              MediaRecorder.isTypeSupported("video/mp4; codecs=hvc1.1.6.L93.B0"),
            ].join(",");

            const canvas = document.getElementById("c");
            const ctx = canvas.getContext("2d");
            ctx.fillStyle = "#ff4400";
            ctx.fillRect(0, 0, 8, 8);
            const vstream = canvas.captureStream(30);
            const vtracks = vstream.getVideoTracks();

            let badMimeErr = "";
            try { new MediaRecorder(vstream, { mimeType: "video/unknown" }); } catch (e) { badMimeErr = e.name; }

            // 1. WebM with timeslice, pause, resume, requestData, and stop
            const rec = new MediaRecorder(vstream, { mimeType: "video/webm; codecs=vp9" });
            const events = [];
            const webmChunks = [];
            rec.onstart = () => events.push("start:" + rec.state);
            rec.onpause = () => events.push("pause:" + rec.state);
            rec.onresume = () => events.push("resume:" + rec.state);
            rec.ondataavailable = (e) => {
              events.push("data:" + (e instanceof BlobEvent) + ":" + (e.data instanceof Blob));
              webmChunks.push(e.data);
            };
            rec.onstop = () => events.push("stop:" + rec.state);

            let prePauseErr = "";
            try { rec.pause(); } catch (e) { prePauseErr = e.name; }

            rec.start(40);
            globalThis.__rec = rec;
            globalThis.__webmChunks = webmChunks;
            globalThis.__events = events;
            globalThis.__meta = [__bare, supported, vstream.active, vtracks.length, vtracks[0].kind, badMimeErr, prePauseErr].join("|");

            // 2. MP4 H.264 recorder
            const mp4Rec = new MediaRecorder(vstream, { mimeType: "video/mp4; codecs=avc1.42E01E" });
            globalThis.__mp4Chunks = [];
            mp4Rec.ondataavailable = (e) => globalThis.__mp4Chunks.push(e.data);
            mp4Rec.start();
            mp4Rec.stop();

            // 3. WAV recorder from AudioContext.createMediaStreamDestination()
            const actx = new AudioContext({ sampleRate: 48000 });
            const buf = actx.createBuffer(1, 2048, 48000);
            buf.getChannelData(0).fill(0.5);
            const src = actx.createBufferSource();
            src.buffer = buf;
            const dest = actx.createMediaStreamDestination();
            src.connect(dest);
            src.start(0);
            const wavRec = new MediaRecorder(dest.stream, { mimeType: "audio/wav" });
            globalThis.__wavChunks = [];
            wavRec.ondataavailable = (e) => globalThis.__wavChunks.push(e.data);
            wavRec.start();
            const twin = new MediaRecorder(dest.stream, { mimeType: "audio/wav" });
            globalThis.__twinChunks = [];
            twin.ondataavailable = (e) => globalThis.__twinChunks.push(e.data);
            twin.start();
            globalThis.__stopWav = () => {
              wavRec.stop();
              twin.stop();
              actx.close();
            };
            "##,
        )
        .expect("media recorder setup runs");
    renders.borrow()[0].render(&mut [0.0; 4096], 2);

    // advance 50ms -> triggers timeslice chunk #1 once the encoder's thread has the frame ready
    runtime.advance_time(50).expect("timeslice tick");
    for _ in 0..1000 {
        runtime
            .execute("if (__webmChunks.length) console.log('piece')")
            .expect("script runs");
        if !runtime.logs().is_empty() {
            break;
        }
        std::thread::sleep(std::time::Duration::from_millis(2));
        // no time passes, as every millisecond would be recorded
        runtime.advance_time(0).expect("timeslice tick");
    }
    runtime
        .execute(
            r#"
            globalThis.__rec.pause();
            globalThis.__rec.resume();
            globalThis.__rec.requestData();
            globalThis.__stopWav();
            globalThis.__emptyErr = "";
            try { new MediaRecorder(new MediaStream()).start(); } catch (e) { globalThis.__emptyErr = e.name; }
            "#,
        )
        .expect("pause/resume/requestData");
    runtime.advance_time(25).expect("post-resume tick");
    runtime
        .execute("globalThis.__rec.stop();")
        .expect("recorder stops");
    runtime.advance_time(1).expect("stop is delivered");
    runtime
        .execute(
            r#"
            (async () => {
              const webmBuf = new Uint8Array(await new Blob(globalThis.__webmChunks).arrayBuffer());
              const mp4Buf = new Uint8Array(await globalThis.__mp4Chunks[0].arrayBuffer());
              const wavBuf = new Uint8Array(await globalThis.__wavChunks[0].arrayBuffer());
              const twinBuf = new Uint8Array(await globalThis.__twinChunks[0].arrayBuffer());
              const toHex = (u) => Array.from(u, (b) => b.toString(16).padStart(2, "0")).join("");
              const webmMagic = webmBuf[0] === 0x1A && webmBuf[1] === 0x45 && webmBuf[2] === 0xDF && webmBuf[3] === 0xA3;
              const mp4Magic = String.fromCharCode(mp4Buf[4], mp4Buf[5], mp4Buf[6], mp4Buf[7]) === "ftyp";
              const wavMagic = String.fromCharCode(wavBuf[0], wavBuf[1], wavBuf[2], wavBuf[3]) === "RIFF"
                && String.fromCharCode(wavBuf[8], wavBuf[9], wavBuf[10], wavBuf[11]) === "WAVE";
              console.log(globalThis.__meta);
              console.log(globalThis.__events.join(","));
              console.log([
                globalThis.__webmChunks.length,
                globalThis.__emptyErr,
                webmMagic,
                mp4Magic,
                wavMagic,
                globalThis.__webmChunks[0].type,
                globalThis.__wavChunks[0].type,
                toHex(twinBuf) === toHex(wavBuf),
              ].join("|"));
              console.log("HEX:" + toHex(webmBuf) + "|" + toHex(mp4Buf) + "|" + toHex(wavBuf));
            })();
            "#,
        )
        .expect("verify recorded blobs");
    runtime.advance_time(10).expect("blob promises settle");
    assert_eq!(
        &runtime.logs()[1..4],
        &[
            "false|true,true,true,true,true,false,false,false,false|true|1|video|NotSupportedError|InvalidStateError",
            "start:recording,data:true:true,pause:recording,resume:recording,data:true:true,data:true:true,stop:inactive",
            "3|NotSupportedError|true|true|true|video/webm; codecs=vp9|audio/wav|true",
        ]
    );
    let hex_line = runtime.logs()[4]
        .strip_prefix("HEX:")
        .expect("hex line present");
    let parts: Vec<&str> = hex_line.split('|').collect();
    assert_eq!(parts.len(), 3);
    let decode_hex = |s: &str| -> Vec<u8> {
        (0..s.len())
            .step_by(2)
            .map(|i| u8::from_str_radix(&s[i..i + 2], 16).expect("hex byte"))
            .collect()
    };
    let webm_demux = ceri_engine::MediaSource::demux_bytes(&decode_hex(parts[0]))
        .expect("webm blob must demux cleanly");
    let recorded: Vec<(i64, &[u8])> = webm_demux
        .video_chunks
        .iter()
        .map(|chunk| (chunk.timestamp_us, &chunk.data[5..]))
        .collect();
    let orange = [0, 0x44, 0xFF, 0xFF];
    assert_eq!(
        recorded,
        [(0, &orange[..]), (50_000, &orange), (75_000, &orange)],
        "the joined pieces hold every frame once"
    );
    let mp4_demux = ceri_engine::MediaSource::demux_bytes(&decode_hex(parts[1]))
        .expect("mp4 blob must demux cleanly");
    assert!(
        !mp4_demux.video_chunks.is_empty(),
        "mp4 should contain recorded video chunks"
    );
    let wav_demux = ceri_engine::MediaSource::demux_bytes(&decode_hex(parts[2]))
        .expect("wav blob must demux cleanly");
    let pcm = wav_demux.pcm_audio.expect("wav should contain pcm audio");
    assert_eq!(
        pcm.samples
            .iter()
            .filter(|&&s| (s - 0.5).abs() < 0.02)
            .count(),
        4096,
        "wav pcm should hold the whole tone in both channels"
    );
}

#[test]
fn subtle_crypto_aes_gcm_hkdf_and_pbkdf2_nist_rfc_vectors() {
    let document = Document::parse("<p></p>").expect("document");
    let mut runtime = ScriptRuntime::new(Rc::new(RefCell::new(document)));
    runtime
        .execute(
            r#"
            (async () => {
              const fromHex = (h) => {
                const out = new Uint8Array(h.length / 2);
                for (let i = 0; i < out.length; i++) out[i] = parseInt(h.slice(i * 2, i * 2 + 2), 16);
                return out;
              };
              const toHex = (buf) => Array.from(new Uint8Array(buf), (b) => b.toString(16).padStart(2, "0")).join("");

              // nist sp 800-38d test case 2 (aes-128-gcm)
              const k2 = await crypto.subtle.importKey("raw", fromHex("00".repeat(16)), "AES-GCM", true, ["encrypt", "decrypt"]);
              const ct2 = await crypto.subtle.encrypt({ name: "AES-GCM", iv: fromHex("00".repeat(12)) }, k2, fromHex("00".repeat(16)));
              const pt2 = await crypto.subtle.decrypt({ name: "AES-GCM", iv: fromHex("00".repeat(12)) }, k2, ct2);

              // nist sp 800-38d test case 4 (aes-128-gcm + aad)
              const aad = fromHex("feedfacedeadbeeffeedfacedeadbeefabaddad2");
              const ptLong = fromHex("d9313225f88406e5a55909c5aff5269a86a7a9531534f7da2e4c303d8a318a721c3c0c95956809532fcf0e2449a6b525b16aedf5aa0de657ba637b39");
              const iv96 = fromHex("cafebabefacedbaddecaf888");
              const k4 = await crypto.subtle.importKey("raw", fromHex("feffe9928665731c6d6a8f9467308308"), "AES-GCM", true, ["encrypt", "decrypt"]);
              const ct4 = await crypto.subtle.encrypt({ name: "AES-GCM", iv: iv96, additionalData: aad }, k4, ptLong);
              const pt4 = await crypto.subtle.decrypt({ name: "AES-GCM", iv: iv96, additionalData: aad }, k4, ct4);

              // tampered tag and tampered AAD must both fail authentication
              const badCt = new Uint8Array(ct4).slice();
              badCt[badCt.length - 1] ^= 0x01;
              let tamperTagErr = "";
              try { await crypto.subtle.decrypt({ name: "AES-GCM", iv: iv96, additionalData: aad }, k4, badCt); } catch (e) { tamperTagErr = e.name; }
              let tamperAadErr = "";
              try { await crypto.subtle.decrypt({ name: "AES-GCM", iv: iv96, additionalData: new Uint8Array([1]) }, k4, ct4); } catch (e) { tamperAadErr = e.name; }

              // nist sp 800-38d test case 10 (aes-192-gcm + aad)
              const k10 = await crypto.subtle.importKey("raw", fromHex("feffe9928665731c6d6a8f9467308308feffe9928665731c"), "AES-GCM", true, ["encrypt", "decrypt"]);
              const ct10 = await crypto.subtle.encrypt({ name: "AES-GCM", iv: iv96, additionalData: aad }, k10, ptLong);

              // nist sp 800-38d test case 16 (aes-256-gcm + aad) and test case 18 (non-96-bit 60b iv)
              const k16 = await crypto.subtle.importKey("raw", fromHex("feffe9928665731c6d6a8f9467308308feffe9928665731c6d6a8f9467308308"), "AES-GCM", true, ["encrypt", "decrypt"]);
              const ct16 = await crypto.subtle.encrypt({ name: "AES-GCM", iv: iv96, additionalData: aad }, k16, ptLong);
              const iv60 = fromHex("9313225df88406e555909c5aff5269aa6a7a9538534f7da1e4c303d2a318a728c3c0c95156809539fcf0e2429a6b525416aedbf5a0de6a57a637b39b");
              const ct18 = await crypto.subtle.encrypt({ name: "AES-GCM", iv: iv60, additionalData: aad }, k16, ptLong);
              const pt18 = await crypto.subtle.decrypt({ name: "AES-GCM", iv: iv60, additionalData: aad }, k16, ct18);

              // generateKey + exportKey raw/jwk + importKey jwk + 96-bit tagLength roundtrip
              const genKey = await crypto.subtle.generateKey({ name: "AES-GCM", length: 256 }, true, ["encrypt", "decrypt"]);
              const jwk = await crypto.subtle.exportKey("jwk", genKey);
              const reimported = await crypto.subtle.importKey("jwk", jwk, "AES-GCM", false, ["encrypt", "decrypt"]);
              const rawLen = (await crypto.subtle.exportKey("raw", genKey)).byteLength;
              const msg = new TextEncoder().encode("hello-ceri-gcm");
              const ct96 = await crypto.subtle.encrypt({ name: "AES-GCM", iv: iv96, tagLength: 96 }, genKey, msg);
              const pt96 = await crypto.subtle.decrypt({ name: "AES-GCM", iv: iv96, tagLength: 96 }, reimported, ct96);
              const gcmRt = new TextDecoder().decode(pt96) === "hello-ceri-gcm" && ct96.byteLength === msg.length + 12 && jwk.alg === "A256GCM" && rawLen === 32;

              // rfc 5869 hkdf test cases 1 and 3
              const ikm = fromHex("0b".repeat(22));
              const hkdfKey = await crypto.subtle.importKey("raw", ikm, "HKDF", false, ["deriveBits", "deriveKey"]);
              const okm1 = await crypto.subtle.deriveBits({ name: "HKDF", hash: "SHA-256", salt: fromHex("000102030405060708090a0b0c"), info: fromHex("f0f1f2f3f4f5f6f7f8f9") }, hkdfKey, 42 * 8);
              const okm3 = await crypto.subtle.deriveBits({ name: "HKDF", hash: "SHA-256", salt: new Uint8Array(0), info: new Uint8Array(0) }, hkdfKey, 42 * 8);
              let hkdfExtErr = "";
              try { await crypto.subtle.importKey("raw", ikm, "HKDF", true, ["deriveBits"]); } catch (e) { hkdfExtErr = e.name; }
              const hkdfAes = await crypto.subtle.deriveKey(
                { name: "HKDF", hash: "SHA-256", salt: fromHex("000102030405060708090a0b0c"), info: fromHex("f0f1f2f3f4f5f6f7f8f9") },
                hkdfKey,
                { name: "AES-GCM", length: 256 },
                true,
                ["encrypt", "decrypt"],
              );
              const hkdfAesRaw = toHex(await crypto.subtle.exportKey("raw", hkdfAes));

              // rfc 6070 pbkdf2-hmac-sha1 and rfc 7914 pbkdf2-hmac-sha256
              const pw = new TextEncoder().encode("password");
              const salt = new TextEncoder().encode("salt");
              const pbKey = await crypto.subtle.importKey("raw", pw, "PBKDF2", false, ["deriveBits", "deriveKey"]);
              const pbSha1_1 = toHex(await crypto.subtle.deriveBits({ name: "PBKDF2", hash: "SHA-1", salt, iterations: 1 }, pbKey, 160));
              const pbSha1_4096 = toHex(await crypto.subtle.deriveBits({ name: "PBKDF2", hash: "SHA-1", salt, iterations: 4096 }, pbKey, 160));
              const pbSha256_1 = toHex(await crypto.subtle.deriveBits({ name: "PBKDF2", hash: "SHA-256", salt, iterations: 1 }, pbKey, 256));
              const pbSha256_4096 = toHex(await crypto.subtle.deriveBits({ name: "PBKDF2", hash: "SHA-256", salt, iterations: 4096 }, pbKey, 256));
              let pbZeroIterErr = "";
              try { await crypto.subtle.deriveBits({ name: "PBKDF2", hash: "SHA-256", salt, iterations: 0 }, pbKey, 128); } catch (e) { pbZeroIterErr = e.name; }
              const pbAes = await crypto.subtle.deriveKey(
                { name: "PBKDF2", hash: "SHA-256", salt, iterations: 2 },
                pbKey,
                { name: "AES-GCM", length: 128 },
                false,
                ["encrypt", "decrypt"],
              );
              const pbCt = await crypto.subtle.encrypt({ name: "AES-GCM", iv: iv96 }, pbAes, msg);
              const pbRt = new TextDecoder().decode(await crypto.subtle.decrypt({ name: "AES-GCM", iv: iv96 }, pbAes, pbCt)) === "hello-ceri-gcm";

              console.log([
                toHex(ct2) === "0388dace60b6a392f328c2b971b2fe78ab6e47d42cec13bdf53a67b21257bddf",
                toHex(pt2) === "00".repeat(16),
                toHex(ct4) === "42831ec2217774244b7221b784d0d49ce3aa212f2c02a4e035c17e2329aca12e21d514b25466931c7d8f6a5aac84aa051ba30b396a0aac973d58e0915bc94fbc3221a5db94fae95ae7121a47",
                toHex(pt4) === toHex(ptLong),
                tamperTagErr,
                tamperAadErr,
                toHex(ct10) === "3980ca0b3c00e841eb06fac4872a2757859e1ceaa6efd984628593b40ca1e19c7d773d00c144c525ac619d18c84a3f4718e2448b2fe324d9ccda27102519498e80f1478f37ba55bd6d27618c",
                toHex(ct16) === "522dc1f099567d07f47f37a32a84427d643a8cdcbfe5c0c97598a2bd2555d1aa8cb08e48590dbb3da7b08b1056828838c5f61e6393ba7a0abcc9f66276fc6ece0f4e1768cddf8853bb2d551b",
                toHex(ct18) === "5a8def2f0c9e53f1f75d7853659e2a20eeb2b22aafde6419a058ab4f6f746bf40fc0c3b780f244452da3ebf1c5d82cdea2418997200ef82e44ae7e3fa44a8266ee1c8eb0c8b5d4cf5ae9f19a",
                toHex(pt18) === toHex(ptLong),
                gcmRt,
              ].join("|"));
              console.log([
                toHex(okm1) === "3cb25f25faacd57a90434f64d0362f2a2d2d0a90cf1a5a4c5db02d56ecc4c5bf34007208d5b887185865",
                toHex(okm3) === "8da4e775a563c18f715f802a063c5a31b8a11f5c5ee1879ec3454e5f3c738d2d9d201395faa4b61a96c8",
                hkdfAesRaw === "3cb25f25faacd57a90434f64d0362f2a2d2d0a90cf1a5a4c5db02d56ecc4c5bf",
                hkdfExtErr,
                pbSha1_1 === "0c60c80f961f0e71f3a9b524af6012062fe037a6",
                pbSha1_4096 === "4b007901b765489abead49d926f721d065a429c1",
                pbSha256_1 === "120fb6cffcf8b32c43e7225256c4f837a86548c92ccc35480805987cb70be17b",
                pbSha256_4096 === "c5e478d59288c841aa530db6845c4c8d962893a001ce4e11a4963873aa98134a",
                pbZeroIterErr,
                pbRt,
              ].join("|"));
            })();
            "#,
        )
        .expect("subtle crypto vector test runs");
    runtime.advance_time(10).expect("crypto promises settle");
    assert_eq!(
        runtime.logs(),
        &[
            "true|true|true|true|OperationError|OperationError|true|true|true|true|true",
            "true|true|true|SyntaxError|true|true|true|true|OperationError|true",
        ]
    );
}

#[test]
fn view_transition_document_lifecycle_snapshots_and_skip() {
    let html = r#"<!doctype html><style>
      #hero { position: absolute; left: 10px; top: 10px; width: 40px; height: 40px; background: #f00; view-transition-name: hero; }
      #dup { position: absolute; left: 60px; top: 10px; width: 20px; height: 20px; background: #00f; }
      ::view-transition-group(hero) { animation-duration: 200ms; animation-timing-function: linear; }
    </style><div id="hero"></div><div id="dup"></div><script>
      const log = [];
      const hero = document.getElementById("hero");
      const vt = document.startViewTransition(() => {
        log.push("cb");
        hero.style.left = "110px";
      });
      vt.updateCallbackDone.then(() => log.push("done"));
      vt.ready.then(() => log.push("ready"));
      vt.finished.then(() => {
        log.push("finished:" + (document.activeViewTransition === null));
        setTimeout(() => {
          const vt2 = document.startViewTransition(() => {
            hero.style.left = "20px";
          });
          vt2.ready.then(() => {
            log.push("vt2-ready");
            vt2.skipTransition();
          });
          vt2.finished.then(() => {
            log.push("vt2-finished");
            setTimeout(() => {
              document.getElementById("dup").style.viewTransitionName = "hero";
              const vt3 = document.startViewTransition(() => {});
              vt3.ready.catch((e) => log.push("dup:" + e.name));
              vt3.finished.then(() => console.log(log.join("|")));
            }, 50);
          });
        }, 50);
      });
    </script>"#;
    let mut bundle = ceri_engine::ResourceBundle::default();
    bundle
        .insert(
            "/index.html",
            "text/html; charset=utf-8",
            html.as_bytes().to_vec(),
        )
        .expect("insert");
    let mut browser = ceri_engine::Browser::new(bundle);
    browser
        .navigate("https://app.ceri.invalid/index.html")
        .expect("navigate");
    {
        let doc = browser.document().expect("doc");
        assert_eq!(doc.borrow().view_transition_phase_name(), "updating-dom");
    }
    // tick 1 (16ms): callback runs and activates animating snapshot phase
    browser.advance_time(16).expect("tick 1");
    {
        let doc = browser.document().expect("doc");
        assert_eq!(doc.borrow().view_transition_phase_name(), "animating");
        assert!(doc.borrow().has_active_view_transition());
        assert!(
            doc.borrow()
                .view_transition_group_names()
                .iter()
                .any(|n| n == "hero")
        );
    }
    // mid-animation at +100ms stays animating
    browser.advance_time(100).expect("mid tick");
    {
        let doc = browser.document().expect("doc");
        assert_eq!(doc.borrow().view_transition_phase_name(), "animating");
    }
    // past 200ms finishes animation and resolves finished promise
    browser.advance_time(150).expect("end tick");
    {
        let doc = browser.document().expect("doc");
        assert_eq!(doc.borrow().view_transition_phase_name(), "finished");
        assert!(!doc.borrow().has_active_view_transition());
    }
    // +60ms fires vt2 timer and skips it inside vt2.ready
    browser.advance_time(60).expect("vt2 timer");
    browser.advance_time(16).expect("vt2 activate and skip");
    {
        let doc = browser.document().expect("doc");
        assert_eq!(doc.borrow().view_transition_phase_name(), "skipped");
    }
    // +60ms fires vt3 duplicate-name timer and rejects ready with invalid state error
    browser.advance_time(60).expect("vt3 timer");
    browser.advance_time(32).expect("vt3 settle");
    assert_eq!(
        browser.console_logs(),
        &["cb|done|ready|finished:true|vt2-ready|vt2-finished|dup:InvalidStateError"]
    );
}

#[cfg(feature = "media")]
#[test]
fn audio_buffer_source_detune_and_worklet_port_roundtrip() {
    struct CaptureDevice(Rc<RefCell<Vec<ceri_engine::AudioRender>>>);
    struct DummyOut;
    impl ceri_engine::AudioOutput for DummyOut {
        fn sample_rate(&self) -> u32 {
            48_000
        }
    }
    impl ceri_engine::AudioDevice for CaptureDevice {
        fn open(
            &self,
            _rate: Option<u32>,
            render: ceri_engine::AudioRender,
        ) -> Result<Box<dyn ceri_engine::AudioOutput>, String> {
            self.0.borrow_mut().push(render);
            Ok(Box::new(DummyOut))
        }
    }

    let renders = Rc::new(RefCell::new(Vec::new()));
    let document = Document::parse("<p></p>").expect("doc");
    let mut runtime = ScriptRuntime::new(Rc::new(RefCell::new(document)));
    runtime.set_audio_device(Some(Rc::new(CaptureDevice(renders.clone()))));
    runtime
        .execute(
            r#"
            (async () => {
              const ctx = new AudioContext({ sampleRate: 48000 });
              const buf = ctx.createBuffer(1, 8, 48000);
              const ch = buf.getChannelData(0);
              for (let i = 0; i < 8; i++) ch[i] = i / 8;
              // detune +1200 cents doubles playback rate from 1.0 to 2.0
              const src = new AudioBufferSourceNode(ctx, {
                buffer: buf,
                playbackRate: 1.0,
                detune: 1200,
                loop: true,
                loopStart: 0,
                loopEnd: 4 / 48000,
              });
              src.connect(ctx.destination);
              src.start(0);

              const procSrc = `
                class EchoProc extends AudioWorkletProcessor {
                  constructor() {
                    super();
                    this.port.onmessage = (e) => {
                      this.port.postMessage({ pong: e.data.ping + 1 });
                    };
                  }
                  process(inputs, outputs) { return true; }
                }
                registerProcessor("echo-proc", EchoProc);
              `;
              const modUrl = URL.createObjectURL(new Blob([procSrc], { type: "application/javascript" }));
              await ctx.audioWorklet.addModule(modUrl);
              const node = new AudioWorkletNode(ctx, "echo-proc");
              const reply = await new Promise((resolve) => {
                node.port.onmessage = (e) => resolve(e.data.pong);
                node.port.postMessage({ ping: 41 });
              });
              console.log([
                src.playbackRate.value,
                src.detune.value,
                src.loop,
                Math.round(src.loopEnd * 48000),
                reply,
                node.port instanceof MessagePort,
              ].join("|"));
            })();
            "#,
        )
        .expect("audio detune + worklet port script");
    for _ in 0..8 {
        runtime.advance_time(20).expect("audio pump");
        if !runtime.logs().is_empty() {
            break;
        }
        std::thread::sleep(std::time::Duration::from_millis(10));
    }
    let captured = renders.borrow().clone();
    assert_eq!(captured.len(), 1);
    let mut pcm = vec![0.0f32; 4 * 2];
    captured[0].render(&mut pcm, 2);
    // at 2x speed with loop [0, 4): frames 0, 2, 0, 2 -> values 0.0, 0.25, 0.0, 0.25
    assert!((pcm[0] - 0.0).abs() < 1e-3, "frame0={}", pcm[0]);
    assert!((pcm[2] - 0.25).abs() < 1e-3, "frame1={}", pcm[2]);
    assert!((pcm[4] - 0.0).abs() < 1e-3, "frame2={}", pcm[4]);
    assert!((pcm[6] - 0.25).abs() < 1e-3, "frame3={}", pcm[6]);
    assert_eq!(runtime.logs(), &["1|1200|true|4|42|true"]);
}

#[cfg(feature = "webgpu")]
#[test]
fn webgpu_hdr_formats_query_set_and_indirect_validation() {
    let document =
        Document::parse(r#"<canvas id="c" width="4" height="4"></canvas>"#).expect("doc");
    let mut runtime = ScriptRuntime::new(Rc::new(RefCell::new(document)));
    runtime
        .execute(
            r#"
            (async () => {
              const adapter = await navigator.gpu.requestAdapter({ forceFallbackAdapter: true });
              const device = await adapter.requestDevice();
              const other = await adapter.requestDevice();

              const hasTs = adapter.features.has("timestamp-query") && device.features.has("timestamp-query");

              // hdr texture formats rgba16float and rgb10a2unorm on textures and canvas context
              const canvas = document.getElementById("c");
              const gctx = canvas.getContext("webgpu");
              gctx.configure({ device, format: "rgba16float", alphaMode: "opaque" });
              const texF16 = gctx.getCurrentTexture();
              const fmtF16 = texF16.format;
              gctx.configure({ device, format: "rgb10a2unorm", alphaMode: "opaque" });
              const tex10 = gctx.getCurrentTexture();
              const fmt10 = tex10.format;

              // timestamp query set write, resolve, and mapped readback
              const tsQs = device.createQuerySet({ type: "timestamp", count: 2, label: "ts" });
              const occQs = device.createQuerySet({ type: "occlusion", count: 2, label: "occ" });
              const resolveBuf = device.createBuffer({
                size: 256,
                usage: GPUBufferUsage.QUERY_RESOLVE | GPUBufferUsage.COPY_SRC,
              });
              const readBuf = device.createBuffer({
                size: 256,
                usage: GPUBufferUsage.COPY_DST | GPUBufferUsage.MAP_READ,
              });
              const enc = device.createCommandEncoder();
              enc.writeTimestamp(tsQs, 0);
              const rp = enc.beginRenderPass({
                colorAttachments: [{
                  view: tex10.createView(),
                  loadOp: "clear",
                  clearValue: { r: 1, g: 0.5, b: 0, a: 1 },
                  storeOp: "store",
                }],
                occlusionQuerySet: occQs,
              });
              rp.beginOcclusionQuery(0);
              rp.endOcclusionQuery();
              rp.end();
              enc.writeTimestamp(tsQs, 1);
              enc.resolveQuerySet(tsQs, 0, 2, resolveBuf, 0);
              enc.copyBufferToBuffer(resolveBuf, 0, readBuf, 0, 16);
              device.queue.submit([enc.finish()]);
              await readBuf.mapAsync(GPUMapMode.READ);
              const tsWords = new BigUint64Array(readBuf.getMappedRange(0, 16));
              const tsValid = tsWords.length === 2 && tsWords[1] >= tsWords[0];
              readBuf.unmap();

              // validation errors: non-indirect buffer, misaligned offset, cross-device queryset
              const plainBuf = device.createBuffer({ size: 64, usage: GPUBufferUsage.STORAGE });
              const indBuf = device.createBuffer({ size: 64, usage: GPUBufferUsage.INDIRECT | GPUBufferUsage.COPY_DST });
              const otherQs = other.createQuerySet({ type: "timestamp", count: 1 });
              const vEnc = device.createCommandEncoder();
              let crossQsErr = "";
              try { vEnc.writeTimestamp(otherQs, 0); } catch (e) { crossQsErr = e.name; }
              const cp = vEnc.beginComputePass();
              let noIndErr = "";
              try { cp.dispatchWorkgroupsIndirect(plainBuf, 0); } catch (e) { noIndErr = e.name; }
              let alignErr = "";
              try { cp.dispatchWorkgroupsIndirect(indBuf, 2); } catch (e) { alignErr = e.name; }
              cp.end();
              vEnc.finish();

              tsQs.destroy();
              occQs.destroy();
              otherQs.destroy();
              console.log([
                hasTs,
                fmtF16,
                fmt10,
                tsQs instanceof GPUQuerySet,
                tsQs.type,
                tsQs.count,
                occQs.type,
                tsValid,
                crossQsErr,
                noIndErr,
                alignErr,
              ].join("|"));
            })();
            "#,
        )
        .expect("webgpu hdr/query/indirect script");
    runtime.advance_time(20).expect("webgpu promises settle");
    assert_eq!(
        runtime.logs(),
        &[
            "true|rgba16float|rgb10a2unorm|true|timestamp|2|occlusion|true|OperationError|OperationError|OperationError"
        ]
    );
}

#[test]
fn subtle_crypto_aes_cbc_ctr_ecdsa_ecdh_p256_vectors() {
    let document = Document::parse("<p></p>").expect("document");
    let mut runtime = ScriptRuntime::new(Rc::new(RefCell::new(document)));
    runtime
        .execute(
            r#"
            (async () => {
              const fromHex = (h) => {
                const out = new Uint8Array(h.length / 2);
                for (let i = 0; i < out.length; i++) out[i] = parseInt(h.slice(i * 2, i * 2 + 2), 16);
                return out;
              };
              const toHex = (buf) => Array.from(new Uint8Array(buf), (b) => b.toString(16).padStart(2, "0")).join("");
              const b64u = (hexStr) => btoa(String.fromCharCode(...fromHex(hexStr))).replace(/\+/g, "-").replace(/\//g, "_").replace(/=+$/, "");

              // aes-cbc nist sp 800-38a f.2.1 + jwk roundtrip + bad padding rejection
              const pt = fromHex("6bc1bee22e409f96e93d7e117393172aae2d8a571e03ac9c9eb76fac45af8e5130c81c46a35ce411e5fbc1191a0a52eff69f2445df4f9b17ad2b417be66c3710");
              const cbcKey = await crypto.subtle.importKey("raw", fromHex("2b7e151628aed2a6abf7158809cf4f3c"), "AES-CBC", true, ["encrypt", "decrypt"]);
              const cbcIv = fromHex("000102030405060708090a0b0c0d0e0f");
              const cbcCt = await crypto.subtle.encrypt({ name: "AES-CBC", iv: cbcIv }, cbcKey, pt);
              const cbcJwk = await crypto.subtle.exportKey("jwk", cbcKey);
              const cbcRe = await crypto.subtle.importKey("jwk", cbcJwk, "AES-CBC", false, ["decrypt"]);
              const cbcPt = await crypto.subtle.decrypt({ name: "AES-CBC", iv: cbcIv }, cbcRe, cbcCt);
              const badCbc = new Uint8Array(cbcCt).slice();
              badCbc[badCbc.length - 1] ^= 1;
              let cbcPadErr = "";
              try { await crypto.subtle.decrypt({ name: "AES-CBC", iv: cbcIv }, cbcRe, badCbc); } catch (e) { cbcPadErr = e.name; }

              // aes-ctr nist sp 800-38a f.5.5 + counter overflow rejection
              const ctrKey = await crypto.subtle.importKey("raw", fromHex("603deb1015ca71be2b73aef0857d77811f352c073b6108d72d9810a30914dff4"), "AES-CTR", true, ["encrypt", "decrypt"]);
              const ctrIv = fromHex("f0f1f2f3f4f5f6f7f8f9fafbfcfdfeff");
              const ctrCt = await crypto.subtle.encrypt({ name: "AES-CTR", counter: ctrIv, length: 64 }, ctrKey, pt);
              const ctrPt = await crypto.subtle.decrypt({ name: "AES-CTR", counter: ctrIv, length: 64 }, ctrKey, ctrCt);
              const ctrJwk = await crypto.subtle.exportKey("jwk", ctrKey);
              let ctrWrapErr = "";
              try { await crypto.subtle.encrypt({ name: "AES-CTR", counter: ctrIv, length: 1 }, ctrKey, new Uint8Array(48)); } catch (e) { ctrWrapErr = e.name; }

              // ecdsa p-256: rfc 6979 a.2.5 exact vector + spki/pkcs8/jwk/raw roundtrip
              const rfcPrivJwk = {
                kty: "EC",
                crv: "P-256",
                x: b64u("60fed4ba255a9d31c961eb74c6356d68c049b8923b61fa6ce669622e60f29fb6"),
                y: b64u("7903fe1008b8bc99a41ae9e95628bc64f2f1b20c2d7e9f5177a3c294d4462299"),
                d: b64u("c9afa9d845ba75166b5c215767b1d6934e50c3db36e89b127b8a622b120f6721"),
                ext: true,
              };
              const rfcPriv = await crypto.subtle.importKey("jwk", rfcPrivJwk, { name: "ECDSA", namedCurve: "P-256" }, true, ["sign"]);
              const pkcs8 = await crypto.subtle.exportKey("pkcs8", rfcPriv);
              const rfcPriv2 = await crypto.subtle.importKey("pkcs8", pkcs8, { name: "ECDSA", namedCurve: "P-256" }, false, ["sign"]);
              const sigSample = await crypto.subtle.sign({ name: "ECDSA", hash: "SHA-256" }, rfcPriv2, new TextEncoder().encode("sample"));
              const kp = await crypto.subtle.generateKey({ name: "ECDSA", namedCurve: "P-256" }, true, ["sign", "verify"]);
              const spki = await crypto.subtle.exportKey("spki", kp.publicKey);
              const pubFromSpki = await crypto.subtle.importKey("spki", spki, { name: "ECDSA", namedCurve: "P-256" }, true, ["verify"]);
              const rawPub = await crypto.subtle.exportKey("raw", pubFromSpki);
              const pubFromRaw = await crypto.subtle.importKey("raw", rawPub, { name: "ECDSA", namedCurve: "P-256" }, false, ["verify"]);
              const msg = new TextEncoder().encode("ceri-p256-message");
              const sig = await crypto.subtle.sign({ name: "ECDSA", hash: "SHA-384" }, kp.privateKey, msg);
              const okVer = await crypto.subtle.verify({ name: "ECDSA", hash: "SHA-384" }, pubFromRaw, sig, msg);
              const badSig = new Uint8Array(sig).slice();
              badSig[0] ^= 0xff;
              const badVer = await crypto.subtle.verify({ name: "ECDSA", hash: "SHA-384" }, pubFromRaw, badSig, msg);

              // ecdh p-256 rfc 5903 vector plus alice/bob derive bits and aes-ctr key
              const alice = await crypto.subtle.generateKey({ name: "ECDH", namedCurve: "P-256" }, true, ["deriveBits", "deriveKey"]);
              const bob = await crypto.subtle.generateKey({ name: "ECDH", namedCurve: "P-256" }, true, ["deriveBits", "deriveKey"]);
              const bitsA = toHex(await crypto.subtle.deriveBits({ name: "ECDH", public: bob.publicKey }, alice.privateKey, 256));
              const bitsB = toHex(await crypto.subtle.deriveBits({ name: "ECDH", public: alice.publicKey }, bob.privateKey, null));
              const bits12 = new Uint8Array(await crypto.subtle.deriveBits({ name: "ECDH", public: bob.publicKey }, alice.privateKey, 12));
              const aesFromDh = await crypto.subtle.deriveKey(
                { name: "ECDH", public: bob.publicKey },
                alice.privateKey,
                { name: "AES-CBC", length: 256 },
                true,
                ["encrypt", "decrypt"],
              );
              const dhCt = await crypto.subtle.encrypt({ name: "AES-CBC", iv: cbcIv }, aesFromDh, msg);
              const dhRt = new TextDecoder().decode(await crypto.subtle.decrypt({ name: "AES-CBC", iv: cbcIv }, aesFromDh, dhCt)) === "ceri-p256-message";

              const rfcDiJwk = {
                kty: "EC", crv: "P-256",
                x: b64u("dad0b65394221cf9b051e1feca5787d098dfe637fc90b9ef945d0c3772581180"),
                y: b64u("5271a0461cdb8252d61f1c456fa3e59ab1f45b33accf5f58389e0577b8990bb3"),
                d: b64u("c88f01f510d9ac3f70a292daa2316de544e9aab8afe84049c62a9c57862d1433"),
              };
              const rfcPubRJwk = {
                kty: "EC", crv: "P-256",
                x: b64u("d12dfb5289c8d4f81208b70270398c342296970a0bccb74c736fc7554494bf63"),
                y: b64u("56fbf3ca366cc23e8157854c13c58d6aac23f046ada30f8353e74f33039872ab"),
              };
              const rfcPrivI = await crypto.subtle.importKey("jwk", rfcDiJwk, { name: "ECDH", namedCurve: "P-256" }, false, ["deriveBits"]);
              const rfcPubR = await crypto.subtle.importKey("jwk", rfcPubRJwk, { name: "ECDH", namedCurve: "P-256" }, true, []);
              const rfcShared = toHex(await crypto.subtle.deriveBits({ name: "ECDH", public: rfcPubR }, rfcPrivI, 256));

              console.log([
                toHex(cbcCt).slice(0, 128) === "7649abac8119b246cee98e9b12e9197d5086cb9b507219ee95db113a917678b273bed6b8e3c1743b7116e69e222295163ff1caa1681fac09120eca307586e1a7",
                toHex(cbcPt) === toHex(pt),
                cbcJwk.alg === "A128CBC",
                cbcPadErr,
                toHex(ctrCt) === "601ec313775789a5b7a7f504bbf3d228f443e3ca4d62b59aca84e990cacaf5c52b0930daa23de94ce87017ba2d84988ddfc9c58db67aada613c2dd08457941a6",
                toHex(ctrPt) === toHex(pt),
                ctrJwk.alg === "A256CTR",
                ctrWrapErr,
              ].join("|"));
              console.log([
                toHex(sigSample) === "efd48b2aacb6a8fd1140dd9cd45e81d69d2c877b56aaf991c34d0ea84eaf3716f7cb1c942d657c41d436c7a1b6e29f65f3e900dbb9aff4064dc4ab2f843acda8",
                okVer,
                !badVer,
                bitsA === bitsB && bitsA.length === 64,
                bits12.length === 2 && (bits12[1] & 0x0f) === 0,
                dhRt,
                rfcShared === "d6840f6b42f6edafd13116e0e12565202fef8e9ece7dce03812464d04b9442de",
              ].join("|"));
            })();
            "#,
        )
        .expect("subtle cbc/ctr/p256 test");
    runtime.advance_time(20).expect("crypto promises settle");
    assert_eq!(
        runtime.logs(),
        &[
            "true|true|true|OperationError|true|true|true|OperationError",
            "true|true|true|true|true|true|true",
        ]
    );
}

#[test]
fn dynamic_import_bytes_and_text_utf8_bom_and_lossy() {
    let document = Document::parse("<p></p>").expect("document");
    let mut bundle = ResourceBundle::default();
    bundle
        .insert(
            "/payload.bin",
            "application/octet-stream",
            vec![0x00, 0x7f, 0x80, 0xff],
        )
        .expect("insert bin");
    bundle
        .insert(
            "/bom.txt",
            "text/plain",
            vec![0xef, 0xbb, 0xbf, b'h', b'i', 0xff],
        )
        .expect("insert bom");
    let base = AppUrl::parse(&format!("{APP_ORIGIN}/index.js")).expect("base url");
    let mut runtime = ScriptRuntime::with_resources(Rc::new(RefCell::new(document)), bundle, base);
    runtime
        .execute(
            r#"
            (async () => {
              const binNs = await import("./payload.bin", { with: { type: "bytes" } });
              const bytes = binNs.default;
              let immutableReject = false;
              try { bytes.buffer.transfer(); } catch (e) { immutableReject = e instanceof TypeError; }
              const txtNs = await import("./bom.txt", { with: { type: "text" } });
              const text = txtNs.default;
              console.log([
                bytes instanceof Uint8Array,
                bytes.buffer.immutable,
                immutableReject,
                Array.from(bytes).join(","),
                text.length === 3,
                text.slice(0, 2) === "hi",
                text.charCodeAt(2) === 0xfffd,
              ].join("|"));
            })();
            "#,
        )
        .expect("dynamic bytes/text script");
    runtime.advance_time(10).expect("promises settle");
    assert_eq!(
        runtime.logs(),
        &["true|true|true|0,127,128,255|true|true|true"]
    );
}

#[test]
fn subtle_crypto_ed25519_x25519_rsa_pss_oaep_vectors() {
    let document = Document::parse("<p></p>").expect("document");
    let mut runtime = ScriptRuntime::new(Rc::new(RefCell::new(document)));
    runtime
        .execute(
            r#"
            (async () => {
              const fromHex = (h) => {
                const out = new Uint8Array(h.length / 2);
                for (let i = 0; i < out.length; i++) out[i] = parseInt(h.slice(i * 2, i * 2 + 2), 16);
                return out;
              };
              const toHex = (buf) => Array.from(new Uint8Array(buf), (b) => b.toString(16).padStart(2, "0")).join("");
              const b64u = (hexStr) => btoa(String.fromCharCode(...fromHex(hexStr))).replace(/\+/g, "-").replace(/\//g, "_").replace(/=+$/, "");

              // ed25519 rfc 8032 section 7.1 test 1 (empty) and test 3 (af82)
              const ed1Jwk = {
                kty: "OKP",
                crv: "Ed25519",
                x: b64u("d75a980182b10ab7d54bfed3c964073a0ee172f3daa62325af021a68f707511a"),
                d: b64u("9d61b19deffd5a60ba844af492ec2cc44449c5697b326919703bac031cae7f60"),
                ext: true,
              };
              const ed1Priv = await crypto.subtle.importKey("jwk", ed1Jwk, "Ed25519", true, ["sign"]);
              const ed1Pkcs8 = await crypto.subtle.exportKey("pkcs8", ed1Priv);
              const ed1PrivRe = await crypto.subtle.importKey("pkcs8", ed1Pkcs8, { name: "Ed25519" }, false, ["sign"]);
              const ed1Sig = await crypto.subtle.sign("Ed25519", ed1PrivRe, new Uint8Array(0));
              const ed1PubRaw = fromHex("d75a980182b10ab7d54bfed3c964073a0ee172f3daa62325af021a68f707511a");
              const ed1Pub = await crypto.subtle.importKey("raw", ed1PubRaw, "Ed25519", true, ["verify"]);
              const ed1Spki = await crypto.subtle.exportKey("spki", ed1Pub);
              const ed1PubRe = await crypto.subtle.importKey("spki", ed1Spki, "Ed25519", true, ["verify"]);
              const ed1Ok = await crypto.subtle.verify("Ed25519", ed1PubRe, ed1Sig, new Uint8Array(0));
              const ed1Bad = new Uint8Array(ed1Sig).slice();
              ed1Bad[0] ^= 1;
              const ed1Fail = await crypto.subtle.verify("Ed25519", ed1PubRe, ed1Bad, new Uint8Array(0));
              const ed3Priv = await crypto.subtle.importKey("jwk", {
                kty: "OKP",
                crv: "Ed25519",
                x: b64u("fc51cd8e6218a1a38da47ed00230f0580816ed13ba3303ac5deb911548908025"),
                d: b64u("c5aa8df43f9f837bedb7442f31dcb7b166d38535076f094b85ce3a2e0b4458f7"),
                ext: true,
              }, "Ed25519", false, ["sign"]);
              const ed3Sig = await crypto.subtle.sign("Ed25519", ed3Priv, fromHex("af82"));
              const edGen = await crypto.subtle.generateKey("Ed25519", true, ["sign", "verify"]);
              const edGenJwk = await crypto.subtle.exportKey("jwk", edGen.privateKey);
              const edGenSig = await crypto.subtle.sign("Ed25519", edGen.privateKey, new TextEncoder().encode("wave13-ed25519"));
              const edGenVer = await crypto.subtle.verify("Ed25519", edGen.publicKey, edGenSig, new TextEncoder().encode("wave13-ed25519"));

              // x25519 rfc 7748 section 6.1 alice/bob + low-order rejection + deriveKey
              const xAlicePriv = await crypto.subtle.importKey("jwk", {
                kty: "OKP",
                crv: "X25519",
                x: b64u("8520f0098930a754748b7ddcb43ef75a0dbf3a0d26381af4eba4a98eaa9b4e6a"),
                d: b64u("77076d0a7318a57d3c16c17251b26645df4c2f87ebc0992ab177fba51db92c2a"),
                ext: true,
              }, "X25519", true, ["deriveBits", "deriveKey"]);
              const xBobPub = await crypto.subtle.importKey(
                "raw",
                fromHex("de9edb7d7b7dc1b4d35b61c2ece435373f8343c85b78674dadfc7e146f882b4f"),
                "X25519",
                true,
                [],
              );
              const xBobSpki = await crypto.subtle.exportKey("spki", xBobPub);
              const xBobPubRe = await crypto.subtle.importKey("spki", xBobSpki, "X25519", true, []);
              const xShared = toHex(await crypto.subtle.deriveBits({ name: "X25519", public: xBobPubRe }, xAlicePriv, 256));
              const xZeroPub = await crypto.subtle.importKey("raw", new Uint8Array(32), "X25519", true, []);
              let xLowOrderErr = "";
              try {
                await crypto.subtle.deriveBits({ name: "X25519", public: xZeroPub }, xAlicePriv, 256);
              } catch (e) {
                xLowOrderErr = e.name;
              }
              const xA = await crypto.subtle.generateKey("X25519", true, ["deriveBits", "deriveKey"]);
              const xB = await crypto.subtle.generateKey("X25519", true, ["deriveBits", "deriveKey"]);
              const xAesA = await crypto.subtle.deriveKey({ name: "X25519", public: xB.publicKey }, xA.privateKey, { name: "AES-GCM", length: 256 }, false, ["encrypt"]);
              const xAesB = await crypto.subtle.deriveKey({ name: "X25519", public: xA.publicKey }, xB.privateKey, { name: "AES-GCM", length: 256 }, false, ["decrypt"]);
              const iv = new Uint8Array(12);
              const xCt = await crypto.subtle.encrypt({ name: "AES-GCM", iv }, xAesA, new TextEncoder().encode("x25519-gcm"));
              const xPt = new TextDecoder().decode(await crypto.subtle.decrypt({ name: "AES-GCM", iv }, xAesB, xCt));

              // rsa-oaep and rsa-pss using pkcs#1 v2.1 example 1.1 1024-bit key + 1024-bit keygen
              const rsaJwk = {
                kty: "RSA",
                n: b64u("a8b3b284af8eb50b387034a860f146c4919f318763cd6c5598c8ae4811a1e0abc4c7e0b082d693a5e7fced675cf4668512772c0cbc64a742c6c630f533c8cc72f62ae833c40bf25842e984bb78bdbf97c0107d55bdb662f5c4e0fab9845cb5148ef7392dd3aaff93ae1e6b667bb3d4247616d4f5ba10d4cfd226de88d39f16fb"),
                e: b64u("010001"),
                d: b64u("53339cfdb79fc8466a655c7316aca85c55fd8f6dd898fdaf119517ef4f52e8fd8e258df93fee180fa0e4ab29693cd83b152a553d4ac4d1812b8b9fa5af0e7f55fe7304df41570926f3311f15c4d65a732c483116ee3d3d2d0af3549ad9bf7cbfb78ad884f84d5beb04724dc7369b31def37d0cf539e9cfcdd3de653729ead5d1"),
                p: b64u("d32737e7267ffe1341b2d5c0d150a81b586fb3132bed2f8d5262864a9cb9f30af38be448598d413a172efb802c21acf1c11c520c2f26a471dcad212eac7ca39d"),
                q: b64u("cc8853d1d54da630fac004f471f281c7b8982d8224a490edbeb33d3e3d5cc93c4765703d1dd791642f1f116a0dd852be2419b2af72bfe9a030e860b0288b5d77"),
                dp: b64u("0e12bf1718e9cef5599ba1c3882fe8046a90874eefce8f2ccc20e4f2741fb0a33a3848aec9c9305fbecbd2d76819967d4671acc6431e4037968db37878e695c1"),
                dq: b64u("95297b0f95a2fa67d00707d609dfd4fc05c89dafc2ef6d6ea55bec771ea333734d9251e79082ecda866efef13c459e1a631386b7e354c899f5f112ca85d71583"),
                qi: b64u("4f456c502493bdc0ed2ab756a3a6ed4d67352a697d4216e93212b127a63d5411ce6fa98d5dbefd73263e3728142743818166ed7dd63687dd2a8ca1d2f4fbd8e1"),
                ext: true,
              };
              const oaepPriv = await crypto.subtle.importKey("jwk", rsaJwk, { name: "RSA-OAEP", hash: "SHA-256" }, true, ["decrypt"]);
              const oaepPub = await crypto.subtle.importKey("jwk", { kty: "RSA", n: rsaJwk.n, e: rsaJwk.e, ext: true }, { name: "RSA-OAEP", hash: "SHA-256" }, true, ["encrypt"]);
              const oaepSpki = await crypto.subtle.exportKey("spki", oaepPub);
              const oaepPkcs8 = await crypto.subtle.exportKey("pkcs8", oaepPriv);
              const oaepPubRe = await crypto.subtle.importKey("spki", oaepSpki, { name: "RSA-OAEP", hash: "SHA-256" }, true, ["encrypt"]);
              const oaepPrivRe = await crypto.subtle.importKey("pkcs8", oaepPkcs8, { name: "RSA-OAEP", hash: "SHA-256" }, true, ["decrypt"]);
              const oaepJwkOut = await crypto.subtle.exportKey("jwk", oaepPubRe);
              let rawExportErr = "";
              try { await crypto.subtle.exportKey("raw", oaepPubRe); } catch (e) { rawExportErr = e.name; }
              const lbl = new TextEncoder().encode("oaep-label");
              const oaepCt = await crypto.subtle.encrypt({ name: "RSA-OAEP", label: lbl }, oaepPubRe, new TextEncoder().encode("secret-oaep"));
              const oaepPt = new TextDecoder().decode(await crypto.subtle.decrypt({ name: "RSA-OAEP", label: lbl }, oaepPrivRe, oaepCt));
              let wrongLblErr = "";
              try {
                await crypto.subtle.decrypt({ name: "RSA-OAEP", label: new TextEncoder().encode("wrong") }, oaepPrivRe, oaepCt);
              } catch (e) {
                wrongLblErr = e.name;
              }

              const pssGen = await crypto.subtle.generateKey(
                { name: "RSA-PSS", modulusLength: 1024, publicExponent: new Uint8Array([1, 0, 1]), hash: "SHA-256" },
                true,
                ["sign", "verify"],
              );
              const pssMsg = new TextEncoder().encode("wave13-rsa-pss");
              const pssSig = await crypto.subtle.sign({ name: "RSA-PSS", saltLength: 32 }, pssGen.privateKey, pssMsg);
              const pssOk = await crypto.subtle.verify({ name: "RSA-PSS", saltLength: 32 }, pssGen.publicKey, pssSig, pssMsg);
              const pssBad = new Uint8Array(pssSig).slice();
              pssBad[0] ^= 0x80;
              const pssFail = await crypto.subtle.verify({ name: "RSA-PSS", saltLength: 32 }, pssGen.publicKey, pssBad, pssMsg);
              const pssJwk = await crypto.subtle.exportKey("jwk", pssGen.publicKey);

              console.log([
                toHex(ed1Sig) === "e5564300c360ac729086e2cc806e828a84877f1eb8e5d974d873e065224901555fb8821590a33bacc61e39701cf9b46bd25bf5f0595bbe24655141438e7a100b",
                ed1Ok,
                !ed1Fail,
                toHex(ed3Sig) === "6291d657deec24024827e69c3abe01a30ce548a284743a445e3680d7db5ac3ac18ff9b538d16f290ae67f760984dc6594a7c15e9716ed28dc027beceea1ec40a",
                edGen.publicKey.algorithm.name === "Ed25519" && edGenJwk.kty === "OKP" && edGenJwk.crv === "Ed25519" && edGenVer,
              ].join("|"));
              console.log([
                xShared === "4a5d9d5ba4ce2de1728e3bf480350f25e07e21c947d19e3376f09b3c1e161742",
                xLowOrderErr,
                xPt === "x25519-gcm",
                oaepPubRe.algorithm.modulusLength === 1024 && oaepPubRe.algorithm.hash.name === "SHA-256",
                oaepJwkOut.alg === "RSA-OAEP-256" && rawExportErr === "NotSupportedError",
                oaepPt === "secret-oaep" && wrongLblErr === "OperationError",
                pssOk && !pssFail && pssJwk.alg === "PS256" && pssGen.publicKey.algorithm.publicExponent.length === 3,
              ].join("|"));
            })();
            "#,
        )
        .expect("subtle ed25519/x25519/rsa test");
    runtime.advance_time(20).expect("crypto promises settle");
    assert_eq!(
        runtime.logs(),
        &[
            "true|true|true|true|true",
            "true|OperationError|true|true|true|true|true",
        ]
    );
}

#[cfg(feature = "webgpu")]
#[test]
fn webgpu_mrt_stencil_and_3d_textures_across_adapters() {
    for mode in ["default", "software"] {
        let document = Document::parse("<p></p>").expect("document");
        let mut runtime = ScriptRuntime::new(Rc::new(RefCell::new(document)));
        let adapter_opts = if mode == "software" {
            r#"{ powerPreference: "software" }"#
        } else {
            "{}"
        };
        let script = format!(
            r#"
            (async () => {{
              const adapter = await navigator.gpu.requestAdapter({adapter_opts});
              const device = await adapter.requestDevice();

              // 1. mrt with 4 targets, mixed formats, independent blend and writeMask
              const mkTarget = (format) => device.createTexture({{
                size: [4, 4],
                format,
                usage: GPUTextureUsage.RENDER_ATTACHMENT | GPUTextureUsage.COPY_SRC,
              }});
              const t0 = mkTarget("rgba8unorm");
              const t1 = mkTarget("bgra8unorm");
              const t2 = mkTarget("rgba8unorm");
              const t3 = mkTarget("rgba8unorm");
              const mrtShader = device.createShaderModule({{
                code: `
                  struct FragOut {{
                    @location(0) c0: vec4<f32>,
                    @location(1) c1: vec4<f32>,
                    @location(2) c2: vec4<f32>,
                    @location(3) c3: vec4<f32>,
                  }};
                  @vertex fn vs(@builtin(vertex_index) vid: u32) -> @builtin(position) vec4<f32> {{
                    return vec4<f32>(0.0, 0.0, 0.0, 1.0);
                  }}
                  @fragment fn fs_mrt() -> FragOut {{
                    return FragOut(
                      vec4<f32>(1.0, 0.0, 0.0, 1.0),
                      vec4<f32>(0.0, 1.0, 0.0, 1.0),
                      vec4<f32>(1.0, 1.0, 1.0, 1.0),
                      vec4<f32>(0.0, 0.0, 1.0, 0.5)
                    );
                  }}
                `,
              }});
              const mrtPipe = device.createRenderPipeline({{
                layout: "auto",
                vertex: {{ module: mrtShader, entryPoint: "vs" }},
                fragment: {{
                  module: mrtShader,
                  entryPoint: "fs_mrt",
                  targets: [
                    {{ format: "rgba8unorm" }},
                    {{ format: "bgra8unorm" }},
                    {{ format: "rgba8unorm", writeMask: GPUColorWrite.GREEN | GPUColorWrite.ALPHA }},
                    {{ format: "rgba8unorm", blend: {{ color: {{}}, alpha: {{}} }} }},
                  ],
                }},
              }});
              let tooManyTargetsErr = "";
              try {{
                device.createRenderPipeline({{
                  layout: "auto",
                  vertex: {{ module: mrtShader, entryPoint: "vs" }},
                  fragment: {{
                    module: mrtShader,
                    entryPoint: "fs_mrt",
                    targets: [
                      {{ format: "rgba8unorm" }},
                      {{ format: "rgba8unorm" }},
                      {{ format: "rgba8unorm" }},
                      {{ format: "rgba8unorm" }},
                      {{ format: "rgba8unorm" }},
                    ],
                  }},
                }});
              }} catch (e) {{ tooManyTargetsErr = e.name; }}

              const enc = device.createCommandEncoder();
              const pass = enc.beginRenderPass({{
                colorAttachments: [
                  {{ view: t0.createView(), loadOp: "clear", clearValue: [0, 0, 0, 1], storeOp: "store" }},
                  {{ view: t1.createView(), loadOp: "clear", clearValue: [0, 0, 0, 1], storeOp: "store" }},
                  {{ view: t2.createView(), loadOp: "clear", clearValue: [0.2, 0.0, 0.4, 1.0], storeOp: "store" }},
                  {{ view: t3.createView(), loadOp: "clear", clearValue: [1.0, 0.0, 0.0, 1.0], storeOp: "store" }},
                ],
              }});
              pass.setPipeline(mrtPipe);
              pass.draw(3);
              pass.end();

              const readPx = async (tex) => {{
                const buf = device.createBuffer({{ size: 256 * 4, usage: GPUBufferUsage.COPY_DST | GPUBufferUsage.MAP_READ }});
                const c = device.createCommandEncoder();
                c.copyTextureToBuffer({{ texture: tex }}, {{ buffer: buf, bytesPerRow: 256 }}, [4, 4, 1]);
                device.queue.submit([c.finish()]);
                await buf.mapAsync(GPUMapMode.READ);
                const px = Array.from(new Uint8Array(buf.getMappedRange()).slice(0, 4));
                buf.unmap();
                buf.destroy();
                return px;
              }};
              device.queue.submit([enc.finish()]);
              const p0 = await readPx(t0);
              const p1 = await readPx(t1);
              const p2 = await readPx(t2);
              const p3 = await readPx(t3);

              // 2. stencil ops with depth24plus-stencil8 + setStencilReference + loadOp load
              const sColor = mkTarget("rgba8unorm");
              const sDs = device.createTexture({{
                size: [4, 4],
                format: "depth24plus-stencil8",
                usage: GPUTextureUsage.RENDER_ATTACHMENT,
              }});
              const greenShader = device.createShaderModule({{
                code: `
                  @vertex fn vs(@builtin(vertex_index) vid: u32) -> @builtin(position) vec4<f32> {{
                    return vec4<f32>(0.0, 0.0, 0.0, 1.0);
                  }}
                  @fragment fn fs() -> @location(0) vec4<f32> {{
                    return vec4<f32>(0.0, 1.0, 0.0, 1.0);
                  }}
                `,
              }});
              const blueShader = device.createShaderModule({{
                code: `
                  @vertex fn vs(@builtin(vertex_index) vid: u32) -> @builtin(position) vec4<f32> {{
                    return vec4<f32>(0.0, 0.0, 0.0, 1.0);
                  }}
                  @fragment fn fs() -> @location(0) vec4<f32> {{
                    return vec4<f32>(0.0, 0.0, 1.0, 1.0);
                  }}
                `,
              }});
              const writeStencilPipe = device.createRenderPipeline({{
                layout: "auto",
                vertex: {{ module: greenShader, entryPoint: "vs" }},
                fragment: {{ module: greenShader, entryPoint: "fs", targets: [{{ format: "rgba8unorm", writeMask: 0 }}] }},
                depthStencil: {{
                  format: "depth24plus-stencil8",
                  depthWriteEnabled: false,
                  depthCompare: "always",
                  stencilFront: {{ compare: "always", failOp: "keep", depthFailOp: "keep", passOp: "replace" }},
                  stencilBack: {{ compare: "always", failOp: "keep", depthFailOp: "keep", passOp: "replace" }},
                  stencilReadMask: 0xff,
                  stencilWriteMask: 0xff,
                }},
              }});
              const testStencilPipe = device.createRenderPipeline({{
                layout: "auto",
                vertex: {{ module: blueShader, entryPoint: "vs" }},
                fragment: {{ module: blueShader, entryPoint: "fs", targets: [{{ format: "rgba8unorm" }}] }},
                depthStencil: {{
                  format: "depth24plus-stencil8",
                  depthWriteEnabled: false,
                  depthCompare: "always",
                  stencilFront: {{ compare: "equal", failOp: "keep", depthFailOp: "keep", passOp: "keep" }},
                  stencilBack: {{ compare: "equal", failOp: "keep", depthFailOp: "keep", passOp: "keep" }},
                  stencilReadMask: 0x0f,
                  stencilWriteMask: 0x00,
                  depthBias: 2,
                  depthBiasSlopeScale: 0.5,
                  depthBiasClamp: 0.01,
                }},
              }});
              let badBiasErr = "";
              try {{
                device.createRenderPipeline({{
                  layout: "auto",
                  vertex: {{ module: blueShader, entryPoint: "vs" }},
                  fragment: {{ module: blueShader, entryPoint: "fs", targets: [{{ format: "rgba8unorm" }}] }},
                  depthStencil: {{
                    format: "depth24plus-stencil8",
                    depthBiasSlopeScale: Number.NaN,
                  }},
                }});
              }} catch (e) {{ badBiasErr = e.name; }}
              const sEnc = device.createCommandEncoder();
              const sp1 = sEnc.beginRenderPass({{
                colorAttachments: [{{ view: sColor.createView(), loadOp: "clear", clearValue: [1, 0, 0, 1], storeOp: "store" }}],
                depthStencilAttachment: {{
                  view: sDs.createView(),
                  depthLoadOp: "clear",
                  depthClearValue: 1.0,
                  depthStoreOp: "store",
                  stencilLoadOp: "clear",
                  stencilClearValue: 0,
                  stencilStoreOp: "store",
                }},
              }});
              sp1.setPipeline(writeStencilPipe);
              sp1.setStencilReference(0x15);
              sp1.draw(3);
              sp1.end();
              const sp2 = sEnc.beginRenderPass({{
                colorAttachments: [{{ view: sColor.createView(), loadOp: "load", storeOp: "store" }}],
                depthStencilAttachment: {{
                  view: sDs.createView(),
                  depthLoadOp: "load",
                  depthStoreOp: "store",
                  stencilLoadOp: "load",
                  stencilStoreOp: "store",
                }},
              }});
              sp2.setPipeline(testStencilPipe);
              sp2.setStencilReference(0x06);
              sp2.draw(3);
              sp2.end();
              device.queue.submit([sEnc.finish()]);
              const sMiss = await readPx(sColor);

              const sEnc2 = device.createCommandEncoder();
              const sp3 = sEnc2.beginRenderPass({{
                colorAttachments: [{{ view: sColor.createView(), loadOp: "load", storeOp: "store" }}],
                depthStencilAttachment: {{
                  view: sDs.createView(),
                  depthLoadOp: "load",
                  depthStoreOp: "store",
                  stencilLoadOp: "load",
                  stencilStoreOp: "store",
                }},
              }});
              sp3.setPipeline(testStencilPipe);
              sp3.setStencilReference(0x05);
              sp3.draw(3);
              sp3.end();
              device.queue.submit([sEnc2.finish()]);
              const sHit = await readPx(sColor);

              // 3. 3d textures: create, writeTexture slices/mips, copyTextureToTexture, compute texture_3d
              let bad3dAtt = "";
              try {{
                device.createTexture({{
                  size: [4, 4, 4],
                  dimension: "3d",
                  format: "rgba8unorm",
                  usage: GPUTextureUsage.RENDER_ATTACHMENT,
                }});
              }} catch (e) {{ bad3dAtt = e.name; }}
              let bad3dDepth = "";
              try {{
                device.createTexture({{
                  size: [4, 4, 4],
                  dimension: "3d",
                  format: "depth32float",
                  usage: GPUTextureUsage.TEXTURE_BINDING,
                }});
              }} catch (e) {{ bad3dDepth = e.name; }}

              const vol = device.createTexture({{
                size: [4, 4, 4],
                dimension: "3d",
                mipLevelCount: 3,
                format: "rgba8unorm",
                usage: GPUTextureUsage.TEXTURE_BINDING | GPUTextureUsage.COPY_DST | GPUTextureUsage.COPY_SRC,
              }});
              const volCopy = device.createTexture({{
                size: [4, 4, 4],
                dimension: "3d",
                mipLevelCount: 3,
                format: "rgba8unorm",
                usage: GPUTextureUsage.TEXTURE_BINDING | GPUTextureUsage.COPY_DST | GPUTextureUsage.COPY_SRC,
              }});
              const sliceCols = [[255, 0, 0, 255], [0, 255, 0, 255], [0, 0, 255, 255], [255, 255, 0, 255]];
              for (let z = 0; z < 4; z++) {{
                const data = new Uint8Array(4 * 4 * 4);
                for (let i = 0; i < 16; i++) data.set(sliceCols[z], i * 4);
                device.queue.writeTexture({{ texture: vol, mipLevel: 0, origin: [0, 0, z] }}, data, {{ bytesPerRow: 16 }}, [4, 4, 1]);
              }}
              const mip1 = new Uint8Array(2 * 2 * 4);
              for (let i = 0; i < 4; i++) mip1.set([40, 80, 120, 255], i * 4);
              device.queue.writeTexture({{ texture: vol, mipLevel: 1, origin: [0, 0, 1] }}, mip1, {{ bytesPerRow: 8 }}, [2, 2, 1]);

              const cEnc = device.createCommandEncoder();
              cEnc.copyTextureToTexture({{ texture: vol, mipLevel: 0 }}, {{ texture: volCopy, mipLevel: 0 }}, [4, 4, 4]);
              cEnc.copyTextureToTexture({{ texture: vol, mipLevel: 1 }}, {{ texture: volCopy, mipLevel: 1 }}, [2, 2, 2]);
              const samp = device.createSampler({{ minFilter: "nearest", magFilter: "nearest", addressModeU: "clamp-to-edge", addressModeV: "clamp-to-edge", addressModeW: "repeat" }});
              const outBuf = device.createBuffer({{ size: 32, usage: GPUBufferUsage.STORAGE | GPUBufferUsage.COPY_SRC }});
              const readBuf = device.createBuffer({{ size: 32, usage: GPUBufferUsage.COPY_DST | GPUBufferUsage.MAP_READ }});
              const csMod = device.createShaderModule({{
                code: `
                  @group(0) @binding(0) var vol: texture_3d<f32>;
                  @group(0) @binding(1) var samp: sampler;
                  @group(0) @binding(2) var<storage, read_write> out: array<u32>;
                  @compute @workgroup_size(1)
                  fn main() {{
                    let d0 = textureDimensions(vol);
                    let d1 = textureDimensions(vol, 1u);
                    let loaded = textureLoad(vol, vec3<u32>(1u, 1u, 2u), 0u);
                    let wrapped = textureSampleLevel(vol, samp, vec3<f32>(0.5, 0.5, 1.375), 0.0);
                    out[0u] = d0.x;
                    out[1u] = d0.y;
                    out[2u] = d0.z;
                    out[3u] = d1.z;
                    out[4u] = u32(loaded.b * 255.0 + 0.5);
                    out[5u] = u32(wrapped.g * 255.0 + 0.5);
                  }}
                `,
              }});
              const csPipe = device.createComputePipeline({{ layout: "auto", compute: {{ module: csMod, entryPoint: "main" }} }});
              const csBg = device.createBindGroup({{
                layout: csPipe.getBindGroupLayout(0),
                entries: [
                  {{ binding: 0, resource: volCopy.createView() }},
                  {{ binding: 1, resource: samp }},
                  {{ binding: 2, resource: {{ buffer: outBuf }} }},
                ],
              }});
              const cp = cEnc.beginComputePass();
              cp.setPipeline(csPipe);
              cp.setBindGroup(0, csBg);
              cp.dispatchWorkgroups(1);
              cp.end();
              cEnc.copyBufferToBuffer(outBuf, 0, readBuf, 0, 32);
              device.queue.submit([cEnc.finish()]);
              await readBuf.mapAsync(GPUMapMode.READ);
              const meta = Array.from(new Uint32Array(readBuf.getMappedRange()).slice(0, 6));
              readBuf.unmap();

              console.log([
                GPUColorWrite.ALL === 15,
                tooManyTargetsErr,
                p0.join(",") === "255,0,0,255",
                p1.join(",") === "0,255,0,255",
                p2[0] > 40 && p2[0] < 60 && p2[1] === 255 && p2[2] > 95 && p2[2] < 110 && p2[3] === 255,
                p3[0] > 120 && p3[0] < 136 && p3[2] > 120 && p3[2] < 136,
                sMiss.join(",") === "255,0,0,255",
                sHit.join(",") === "0,0,255,255",
                badBiasErr,
                bad3dAtt,
                bad3dDepth,
                vol.dimension === "3d" && vol.depthOrArrayLayers === 4 && vol.mipLevelCount === 3,
                meta.join(",") === "4,4,4,2,255,255",
              ].join("|"));
            }})();
            "#
        );
        runtime
            .execute(&script)
            .expect("webgpu mrt/stencil/3d script");
        runtime.advance_time(30).expect("webgpu promises settle");
        assert_eq!(
            runtime.logs(),
            &[
                "true|OperationError|true|true|true|true|true|true|OperationError|OperationError|OperationError|true|true"
            ],
            "webgpu mrt/stencil/3d mismatch on adapter mode {mode}"
        );
    }
}

#[test]
fn view_transition_suppress_ua_anim_and_inherit_timing() {
    // animation: none suppresses ua fade/morph duration across inherited pseudos
    let html_none = r#"
    <style>
      :root { view-transition-name: none; }
      #box { width: 40px; height: 40px; background: #0a0; view-transition-name: card; }
      ::view-transition-group(card) { animation: none; }
    </style><div id="box"></div><script>
      const box = document.getElementById("box");
      const vt = document.startViewTransition(() => { box.style.width = "80px"; });
      vt.finished.then(() => console.log("suppressed-finished"));
    </script>"#;
    let mut bundle = ceri_engine::ResourceBundle::default();
    bundle
        .insert(
            "/none.html",
            "text/html; charset=utf-8",
            html_none.as_bytes().to_vec(),
        )
        .expect("insert");
    let mut browser = ceri_engine::Browser::new(bundle);
    browser
        .navigate("https://app.ceri.invalid/none.html")
        .expect("navigate");
    browser.advance_time(16).expect("activate");
    assert_eq!(
        browser
            .document()
            .expect("doc")
            .borrow()
            .view_transition_phase_name(),
        "finished"
    );
    assert_eq!(browser.console_logs(), &["suppressed-finished"]);

    // animation-name: none on old suppresses old while group and new still crossfade
    let html_name_only = r#"
    <style>
      #box { width: 40px; height: 40px; background: #0a0; view-transition-name: card; }
      ::view-transition-old(card) { animation-name: none; }
    </style><div id="box"></div><script>
      const box = document.getElementById("box");
      document.startViewTransition(() => { box.style.width = "80px"; });
    </script>"#;
    let mut bundle2 = ceri_engine::ResourceBundle::default();
    bundle2
        .insert(
            "/name.html",
            "text/html; charset=utf-8",
            html_name_only.as_bytes().to_vec(),
        )
        .expect("insert");
    let mut browser2 = ceri_engine::Browser::new(bundle2);
    browser2
        .navigate("https://app.ceri.invalid/name.html")
        .expect("navigate");
    browser2.advance_time(16).expect("activate");
    assert_eq!(
        browser2
            .document()
            .expect("doc")
            .borrow()
            .view_transition_phase_name(),
        "animating"
    );
    browser2.advance_time(260).expect("finish");
    assert_eq!(
        browser2
            .document()
            .expect("doc")
            .borrow()
            .view_transition_phase_name(),
        "finished"
    );
}

#[test]
fn es2025_stdlib_iterator_set_promise_try_and_error_is_error() {
    let document = Document::parse("<p></p>").expect("document");
    let mut runtime = ScriptRuntime::new(Rc::new(RefCell::new(document)));
    runtime.install_test262_host();
    runtime
        .execute(
            r#"
            (async () => {
              // iterator helpers: lazy chain, flatMap inner/outer close, early exit, and errors
              const closed = [];
              const outerIter = {
                i: 0,
                [Symbol.iterator]() { return this; },
                next() {
                  this.i++;
                  return this.i <= 5 ? { value: this.i, done: false } : { value: undefined, done: true };
                },
                return() {
                  closed.push("outer");
                  return {};
                },
              };
              const innerClosed = [];
              const seq = Iterator.from(outerIter)
                .drop(1)
                .map((x) => x * 10)
                .filter((x) => x >= 20)
                .flatMap((x) => ({
                  idx: 0,
                  [Symbol.iterator]() { return this; },
                  next() {
                    this.idx++;
                    return this.idx <= 2 ? { value: x + this.idx, done: false } : { value: undefined, done: true };
                  },
                  return() {
                    innerClosed.push(x);
                    return {};
                  },
                }))
                .take(3);
              const taken = seq.toArray();

              // helper .return() closes active inner iterator and still closes outer on abrupt inner return
              const abruptOuterClosed = [];
              const badFlat = Iterator.from({
                next() { return { value: 1, done: false }; },
                return() { abruptOuterClosed.push("outer-closed"); return {}; },
              }).flatMap(() => ({
                next() { return { value: 9, done: false }; },
                return() { throw new RangeError("inner-boom"); },
              }));
              badFlat.next();
              let innerReturnErr = "";
              try { badFlat.return(); } catch (e) { innerReturnErr = e.name + ":" + e.message; }

              // non-object .return() result rejects per ecma-262 IteratorClose
              let badCloseErr = "";
              try {
                Iterator.from({
                  next() { return { value: 1, done: false }; },
                  return() { return 42; },
                }).take(1).toArray();
              } catch (e) { badCloseErr = e.name; }

              // aggregate consumers and short-circuiting
              const visited = [];
              const sum = Iterator.from([1, 2, 3, 4]).reduce((a, b) => a + b, 10);
              Iterator.from("ab").forEach((ch, idx) => visited.push(ch + idx));
              let someClosed = false;
              const hasTwo = Iterator.from({
                i: 0,
                next() { return { value: ++this.i, done: false }; },
                return() { someClosed = true; return {}; },
              }).some((v) => v === 2);
              let everyClosed = false;
              const allSmall = Iterator.from({
                i: 0,
                next() { return { value: ++this.i, done: false }; },
                return() { everyClosed = true; return {}; },
              }).every((v) => v < 3);
              const found = Iterator.from([5, 7, 9]).find((v) => v > 6);
              let negTakeErr = "";
              try { Iterator.from([1]).take(-1); } catch (e) { negTakeErr = e.name; }
              const fracNegZeroTake = Iterator.from([1, 2]).take(-0.5).toArray();
              const negZeroDrop = Iterator.from([8, 9]).drop(-0).toArray();

              // es2025 set methods including custom set-like records, early close, and -0 normalization
              const sA = new Set([1, 2, -0]);
              const sB = new Set([2, 3]);
              const setLikeClosed = [];
              const setLike = {
                size: 3,
                has(v) { return v === 1 || v === 2 || v === 9; },
                keys() {
                  let idx = 0;
                  const vals = [1, 2, 9];
                  return {
                    next() { return idx < vals.length ? { value: vals[idx++], done: false } : { done: true }; },
                    return() { setLikeClosed.push("closed"); return {}; },
                  };
                },
              };
              const u = [...sA.union(sB)];
              const inter = [...sA.intersection(setLike)];
              const diff = [...sA.difference(sB)];
              const sym = [...sA.symmetricDifference(sB)];
              const subTrue = sA.isSubsetOf(new Set([0, 1, 2, 4]));
              const supTrue = new Set([1, 2, 3]).isSupersetOf(sB);
              const supFalseEarly = new Set([1, 2]).isSupersetOf({
                size: 2,
                has() { return false; },
                keys() {
                  let step = 0;
                  return {
                    next() { return step++ === 0 ? { value: 99, done: false } : { value: 100, done: false }; },
                    return() { setLikeClosed.push("sup-early"); return {}; },
                  };
                },
              });
              const disjFalse = new Set([1, 2, 3, 4]).isDisjointFrom(setLike);
              const zeroCheck = sA.union(new Set([+0])).size === 3 && Object.is([...sA.union(new Set())][2], 0);

              // promise.try with sync value, forwarded args, sync throw, and subclass
              class CustomPromise extends Promise {}
              const trySync = await Promise.try((a, b) => a + b, 19, 23);
              let tryThrowMsg = "";
              await Promise.try((tag) => { throw new TypeError(tag); }, "try-fail").catch((e) => {
                tryThrowMsg = e.name + ":" + e.message;
              });
              const subTry = CustomPromise.try(() => 7);

              // error.isError on builtins, subclasses, DOMException, synthetic objects, and cross-realm
              class SubError extends TypeError {}
              const fake = Object.create(Error.prototype);
              const realmCtor = $262.createRealm().global.Error;
              const crossErr = new realmCtor("x");

              console.log([
                taken.join(",") === "21,22,31",
                closed.join(",") === "outer" && innerClosed.join(",") === "30",
                abruptOuterClosed.join(",") === "outer-closed" && innerReturnErr === "RangeError:inner-boom",
                badCloseErr === "TypeError",
                sum === 20 && visited.join(",") === "a0,b1",
                someClosed && hasTwo && everyClosed && !allSmall && found === 7,
                negTakeErr === "RangeError" && fracNegZeroTake.length === 0 && negZeroDrop.join(",") === "8,9",
                u.join(",") === "1,2,0,3" && inter.join(",") === "1,2" && diff.join(",") === "1,0",
                sym.join(",") === "1,0,3" && subTrue && supTrue && !supFalseEarly && !disjFalse && zeroCheck,
                setLikeClosed.join(",") === "sup-early,closed",
                trySync === 42 && tryThrowMsg === "TypeError:try-fail" && (subTry instanceof CustomPromise),
                Error.isError(new Error("a")) && Error.isError(new SubError("b")),
                Error.isError(new DOMException("c", "AbortError")) && Error.isError(crossErr),
                !Error.isError(fake) && !Error.isError({ name: "Error", message: "fake" }) && !Error.isError(null),
              ].join("|"));
            })();
            "#,
        )
        .expect("es2025 script");
    runtime.advance_time(30).expect("settle promises");
    assert_eq!(
        runtime.logs(),
        &["true|true|true|true|true|true|true|true|true|true|true|true|true|true"]
    );
}

#[test]
fn subtle_crypto_ecdsa_ecdh_p384_vectors() {
    let document = Document::parse("<p></p>").expect("document");
    let mut runtime = ScriptRuntime::new(Rc::new(RefCell::new(document)));
    runtime
        .execute(
            r#"
            (async () => {
              const fromHex = (h) => {
                const out = new Uint8Array(h.length / 2);
                for (let i = 0; i < out.length; i++) out[i] = parseInt(h.slice(i * 2, i * 2 + 2), 16);
                return out;
              };
              const toHex = (buf) => Array.from(new Uint8Array(buf), (b) => b.toString(16).padStart(2, "0")).join("");
              const b64u = (hexStr) => btoa(String.fromCharCode(...fromHex(hexStr))).replace(/\+/g, "-").replace(/\//g, "_").replace(/=+$/, "");

              // rfc 6979 appendix a.2.6 p-384 sha-384 vector
              const privJwk = {
                kty: "EC",
                crv: "P-384",
                alg: "ES384",
                x: b64u("EC3A4E415B4E19A4568618029F427FA5DA9A8BC4AE92E02E06AAE5286B300C64DEF8F0EA9055866064A254515480BC13"),
                y: b64u("8015D9B72D7D57244EA8EF9AC0C621896708A59367F9DFB9F54CA84B3F1C9DB1288B231C3AE0D4FE7344FD2533264720"),
                d: b64u("6B9D3DAD2E1B8C1C05B19875B6659F4DE23C3B667BF297BA9AA47740787137D896D5724E4C70A825F872C9EA60D2EDF5"),
                ext: true,
              };
              const ecPriv = await crypto.subtle.importKey("jwk", privJwk, { name: "ECDSA", namedCurve: "P-384" }, true, ["sign"]);
              const pkcs8 = await crypto.subtle.exportKey("pkcs8", ecPriv);
              const ecPrivRe = await crypto.subtle.importKey("pkcs8", pkcs8, { name: "ECDSA", namedCurve: "P-384" }, true, ["sign"]);
              const sigSample = await crypto.subtle.sign({ name: "ECDSA", hash: "SHA-384" }, ecPrivRe, new TextEncoder().encode("sample"));
              const sigTest = await crypto.subtle.sign({ name: "ECDSA", hash: "SHA-384" }, ecPrivRe, new TextEncoder().encode("test"));

              const pubRawBytes = fromHex(
                "04"
                + "EC3A4E415B4E19A4568618029F427FA5DA9A8BC4AE92E02E06AAE5286B300C64DEF8F0EA9055866064A254515480BC13"
                + "8015D9B72D7D57244EA8EF9AC0C621896708A59367F9DFB9F54CA84B3F1C9DB1288B231C3AE0D4FE7344FD2533264720"
              );
              const ecPub = await crypto.subtle.importKey("raw", pubRawBytes, { name: "ECDSA", namedCurve: "P-384" }, true, ["verify"]);
              const spki = await crypto.subtle.exportKey("spki", ecPub);
              const ecPubRe = await crypto.subtle.importKey("spki", spki, { name: "ECDSA", namedCurve: "P-384" }, true, ["verify"]);
              const pubRawOut = await crypto.subtle.exportKey("raw", ecPubRe);
              const pubJwkOut = await crypto.subtle.exportKey("jwk", ecPubRe);

              const vSample = await crypto.subtle.verify({ name: "ECDSA", hash: "SHA-384" }, ecPubRe, sigSample, new TextEncoder().encode("sample"));
              const badSig = new Uint8Array(sigSample).slice();
              badSig[0] ^= 1;
              const vBad = await crypto.subtle.verify({ name: "ECDSA", hash: "SHA-384" }, ecPubRe, badSig, new TextEncoder().encode("sample"));

              // keygen + sha-256 and sha-512 ecdsa roundtrips
              const genEcdsa = await crypto.subtle.generateKey({ name: "ECDSA", namedCurve: "P-384" }, true, ["sign", "verify"]);
              const sig256 = await crypto.subtle.sign({ name: "ECDSA", hash: "SHA-256" }, genEcdsa.privateKey, new TextEncoder().encode("p384-256"));
              const ver256 = await crypto.subtle.verify({ name: "ECDSA", hash: "SHA-256" }, genEcdsa.publicKey, sig256, new TextEncoder().encode("p384-256"));
              const sig512 = await crypto.subtle.sign({ name: "ECDSA", hash: "SHA-512" }, genEcdsa.privateKey, new TextEncoder().encode("p384-512"));
              const ver512 = await crypto.subtle.verify({ name: "ECDSA", hash: "SHA-512" }, genEcdsa.publicKey, sig512, new TextEncoder().encode("p384-512"));

              // jwk mismatch rejection
              let badAlgErr = "";
              try {
                await crypto.subtle.importKey("jwk", { ...privJwk, alg: "ES256" }, { name: "ECDSA", namedCurve: "P-384" }, false, ["sign"]);
              } catch (e) { badAlgErr = e.name; }

              // rfc 5903 section 8.2 ecdh p-384 vector + deriveKey + bounds checks
              const ecdhI = await crypto.subtle.importKey("jwk", {
                kty: "EC",
                crv: "P-384",
                x: b64u("667842D7D180AC2CDE6F74F37551F55755C7645C20EF73E31634FE72B4C55EE6DE3AC808ACB4BDB4C88732AEE95F41AA"),
                y: b64u("9482ED1FC0EEB9CAFC4984625CCFC23F65032149E0E144ADA024181535A0F38EEB9FCFF3C2C947DAE69B4C634573A81C"),
                d: b64u("099F3C7034D4A2C699884D73A375A67F7624EF7C6B3C0F160647B67414DCE655E35B538041E649EE3FAEF896783AB194"),
                ext: true,
              }, { name: "ECDH", namedCurve: "P-384" }, true, ["deriveBits", "deriveKey"]);
              const ecdhRPub = await crypto.subtle.importKey("raw", fromHex(
                "04"
                + "E558DBEF53EECDE3D3FCCFC1AEA08A89A987475D12FD950D83CFA41732BC509D0D1AC43A0336DEF96FDA41D0774A3571"
                + "DCFBEC7AACF3196472169E838430367F66EEBE3C6E70C416DD5F0C68759DD1FFF83FA40142209DFF5EAAD96DB9E6386C"
              ), { name: "ECDH", namedCurve: "P-384" }, true, []);
              const sharedFull = toHex(await crypto.subtle.deriveBits({ name: "ECDH", public: ecdhRPub }, ecdhI, 384));
              const sharedNull = toHex(await crypto.subtle.deriveBits({ name: "ECDH", public: ecdhRPub }, ecdhI, null));
              let overBitsErr = "";
              try {
                await crypto.subtle.deriveBits({ name: "ECDH", public: ecdhRPub }, ecdhI, 385);
              } catch (e) { overBitsErr = e.name; }

              const ka = await crypto.subtle.generateKey({ name: "ECDH", namedCurve: "P-384" }, true, ["deriveBits", "deriveKey"]);
              const kb = await crypto.subtle.generateKey({ name: "ECDH", namedCurve: "P-384" }, true, ["deriveBits", "deriveKey"]);
              const aesA = await crypto.subtle.deriveKey({ name: "ECDH", public: kb.publicKey }, ka.privateKey, { name: "AES-GCM", length: 256 }, false, ["encrypt"]);
              const aesB = await crypto.subtle.deriveKey({ name: "ECDH", public: ka.publicKey }, kb.privateKey, { name: "AES-GCM", length: 256 }, false, ["decrypt"]);
              const iv = new Uint8Array(12);
              const ct = await crypto.subtle.encrypt({ name: "AES-GCM", iv }, aesA, new TextEncoder().encode("ecdh-p384"));
              const pt = new TextDecoder().decode(await crypto.subtle.decrypt({ name: "AES-GCM", iv }, aesB, ct));

              console.log([
                toHex(sigSample) === "94edbb92a5ecb8aad4736e56c691916b3f88140666ce9fa73d64c4ea95ad133c81a648152e44acf96e36dd1e80fabe4699ef4aeb15f178cea1fe40db2603138f130e740a19624526203b6351d0a3a94fa329c145786e679e7b82c71a38628ac8",
                toHex(sigTest) === "8203b63d3c853e8d77227fb377bcf7b7b772e97892a80f36ab775d509d7a5feb0542a7f0812998da8f1dd3ca3cf023dbddd0760448d42d8a43af45af836fce4de8be06b485e9b61b827c2f13173923e06a739f040649a667bf3b828246baa5a5",
                new Uint8Array(pubRawOut).length === 97 && pubJwkOut.crv === "P-384" && vSample && !vBad,
                ver256 && ver512 && badAlgErr === "DataError",
                sharedFull === "11187331c279962d93d604243fd592cb9d0a926f422e47187521287e7156c5c4d603135569b9e9d09cf5d4a270f59746",
                sharedNull === sharedFull && overBitsErr === "OperationError" && pt === "ecdh-p384",
              ].join("|"));
            })();
            "#,
        )
        .expect("subtle p384 script");
    runtime
        .advance_time(30)
        .expect("subtle p384 promises settle");
    assert_eq!(runtime.logs(), &["true|true|true|true|true|true"]);
}

#[cfg(feature = "media")]
#[test]
fn web_audio_biquad_frequency_response_and_panner_listener() {
    struct CaptureDevice(Rc<RefCell<Vec<ceri_engine::AudioRender>>>);
    struct DummyOut;
    impl ceri_engine::AudioOutput for DummyOut {
        fn sample_rate(&self) -> u32 {
            48_000
        }
    }
    impl ceri_engine::AudioDevice for CaptureDevice {
        fn open(
            &self,
            _rate: Option<u32>,
            render: ceri_engine::AudioRender,
        ) -> Result<Box<dyn ceri_engine::AudioOutput>, String> {
            self.0.borrow_mut().push(render);
            Ok(Box::new(DummyOut))
        }
    }

    let renders = Rc::new(RefCell::new(Vec::new()));
    let document = Document::parse("<p></p>").expect("doc");
    let mut runtime = ScriptRuntime::new(Rc::new(RefCell::new(document)));
    runtime.set_audio_device(Some(Rc::new(CaptureDevice(renders.clone()))));
    runtime
        .execute(
            r#"
            const ctx = new AudioContext({ sampleRate: 48000 });
            const bq = ctx.createBiquadFilter();
            bq.type = "lowpass";
            bq.frequency.value = 1000;
            // webaudio lowpass/highpass Q is specified in dB, so -3.01dB yields sqrt(0.5) at cutoff
            bq.Q.value = 20 * Math.log10(Math.SQRT1_2);
            const freqs = new Float32Array([-1, 0, 1000, 10000, 24000, 24001, NaN, Infinity]);
            const mags = new Float32Array(freqs.length);
            const phases = new Float32Array(freqs.length);
            bq.getFrequencyResponse(freqs, mags, phases);

            bq.type = "highpass";
            const hpM = new Float32Array(3);
            const hpP = new Float32Array(3);
            bq.getFrequencyResponse(new Float32Array([100, 1000, 10000]), hpM, hpP);

            bq.type = "peaking";
            bq.Q.value = 2;
            bq.gain.value = 6;
            const pkM = new Float32Array(2);
            const pkP = new Float32Array(2);
            bq.getFrequencyResponse(new Float32Array([10, 1000]), pkM, pkP);

            let mismatchErr = "";
            try {
              bq.getFrequencyResponse(new Float32Array(2), new Float32Array(3), new Float32Array(2));
            } catch (e) { mismatchErr = e.name; }

            // constant 1.0 stereo buffer routed through spatial PannerNode
            const buf = ctx.createBuffer(2, 128, 48000);
            buf.getChannelData(0).fill(0.5);
            buf.getChannelData(1).fill(0.5);
            const src = ctx.createBufferSource();
            src.buffer = buf;
            src.loop = true;

            const panner = new PannerNode(ctx, {
              panningModel: "equalpower",
              distanceModel: "inverse",
              refDistance: 1,
              maxDistance: 100,
              rolloffFactor: 1,
              coneInnerAngle: 60,
              coneOuterAngle: 120,
              coneOuterGain: 0.25,
            });
            src.connect(panner);
            panner.connect(ctx.destination);
            src.start(0);

            // initially listener at (0,0,0) fwd=(0,0,-1) up=(0,1,0); place source directly right at x=+2 (dist=2 -> gain=0.5)
            panner.setPosition(2, 0, 0);
            panner.setOrientation(-1, 0, 0);

            let enumErr = "";
            let rangeErr = "";
            let coneErr = "";
            try { panner.panningModel = "bad"; } catch (e) { enumErr = e.name; }
            try { panner.refDistance = -1; } catch (e) { rangeErr = e.name; }
            try { panner.coneOuterGain = 1.5; } catch (e) { coneErr = e.name; }

            globalThis.__testPanner = panner;
            globalThis.__testCtx = ctx;

            console.log([
              Number.isNaN(mags[0]) && Number.isNaN(phases[0]),
              Math.abs(mags[1] - 1.0) < 1e-4 && Math.abs(mags[2] - Math.SQRT1_2) < 0.02,
              mags[3] < 0.05 && Number.isNaN(mags[5]) && Number.isNaN(mags[6]) && Number.isNaN(mags[7]),
              Number.isNaN(phases[5]) && !Number.isNaN(mags[4]),
              hpM[0] < 0.1 && Math.abs(hpM[1] - Math.SQRT1_2) < 0.02 && hpM[2] > 0.98,
              Math.abs(pkM[0] - 1.0) < 0.02 && pkM[1] > 1.9,
              mismatchErr === "InvalidAccessError",
              panner instanceof PannerNode && panner instanceof AudioNode && ctx.listener instanceof AudioListener,
              enumErr === "" && rangeErr === "RangeError" && coneErr === "InvalidStateError",
            ].join("|"));
            "#,
        )
        .expect("webaudio filter and panner script");

    assert_eq!(
        runtime.logs(),
        &["true|true|true|true|true|true|true|true|true"]
    );

    let captured = renders.borrow().clone();
    assert_eq!(captured.len(), 1);
    let mut pcm = vec![0.0f32; 128 * 2];
    captured[0].render(&mut pcm, 2);
    // right-only at dist=2 inverse (atten=0.5): left ~ 0, right ~ (0.5+0.5)*0.5 = 0.5
    assert!(pcm[0].abs() < 1e-3, "right-pan L={}", pcm[0]);
    assert!((pcm[1] - 0.5).abs() < 1e-3, "right-pan R={}", pcm[1]);

    // rotate listener forward to face (0,0,+1) with up (0,1,0): listener right becomes (-1,0,0),
    // so source at (+2,0,0) flips to listener left, and point cone away (orient +1,0,0) applies coneOuterGain 0.25
    runtime
        .execute(
            r#"
            __testCtx.listener.setOrientation(0, 0, 1, 0, 1, 0);
            __testPanner.setOrientation(1, 0, 0);
            __testPanner.panningModel = "HRTF";
            "#,
        )
        .expect("rotate listener and cone");
    pcm.fill(0.0);
    captured[0].render(&mut pcm, 2);
    // atten = 0.5 (dist) * 0.25 (cone) * 0.96 (HRTF edge bias) = 0.12
    assert!((pcm[0] - 0.12).abs() < 1e-3, "left-pan+cone L={}", pcm[0]);
    assert!(pcm[1].abs() < 1e-3, "left-pan+cone R={}", pcm[1]);

    // linear distance model at halfway (ref=1, max=11, dist=6 -> 0.5), centered directly ahead
    runtime
        .execute(
            r#"
            __testPanner.panningModel = "equalpower";
            __testPanner.distanceModel = "linear";
            __testPanner.refDistance = 1;
            __testPanner.maxDistance = 11;
            __testPanner.rolloffFactor = 1;
            __testPanner.coneInnerAngle = 360;
            __testCtx.listener.setOrientation(0, 0, -1, 0, 1, 0);
            __testPanner.setPosition(0, 0, -6);
            "#,
        )
        .expect("linear center distance");
    pcm.fill(0.0);
    captured[0].render(&mut pcm, 2);
    // center passthrough (in_l=0.5, in_r=0.5) * 0.5 = 0.25 per channel
    assert!((pcm[0] - 0.25).abs() < 1e-3, "linear-center L={}", pcm[0]);
    assert!((pcm[1] - 0.25).abs() < 1e-3, "linear-center R={}", pcm[1]);
}

// a web api left out of the build is missing from pages rather than present and broken
#[test]
fn web_apis_exist_exactly_when_their_feature_is_built() {
    let found = run(r#"const canvas = document.createElement("canvas");
        const has = (name) => typeof globalThis[name] !== "undefined";
        console.log(
            "gpu" in navigator && navigator.gpu !== undefined,
            has("GPUAdapter"),
            canvas.getContext("webgpu") !== null,
        );
        console.log(
            has("AudioContext"),
            has("Audio"),
            has("HTMLVideoElement"),
            has("MediaRecorder"),
            has("VTTCue"),
            typeof canvas.captureStream === "function",
            typeof document.createElement("video").play === "function",
        );
        console.log(has("VideoDecoder"), has("VideoFrame"), has("ImageDecoder"));"#)
    .expect("feature probe");
    let row = |built: bool, count: usize| vec![built.to_string(); count].join(" ");
    let expected = [
        row(cfg!(feature = "webgpu"), 3),
        row(cfg!(feature = "media"), 7),
        row(cfg!(feature = "webcodecs"), 3),
    ]
    .join("\n");
    assert_eq!(found, expected);
}

#[cfg(feature = "webcodecs")]
#[test]
fn video_frames_copy_crop_and_convert_every_pixel_format() {
    let document = Document::parse("<p></p>").expect("document");
    let mut runtime = ScriptRuntime::new(Rc::new(RefCell::new(document)));
    runtime
        .execute(
            r#"
            const name = f => { try { f(); return "ok" } catch (e) { return e.name } };
            const bytes = (n, f) => new Uint8Array(n).map((_, i) => f(i));
            (async () => {
              const rgba = bytes(4 * 2 * 4, i => i);
              const frame = new VideoFrame(rgba, {format: "RGBA", codedWidth: 4, codedHeight: 2,
                timestamp: 5, visibleRect: {x: 1, y: 1, width: 2, height: 1}});
              const out = new Uint8Array(frame.allocationSize());
              await frame.copyTo(out);
              console.log(frame.codedWidth, frame.displayWidth, frame.visibleRect.x, out.join());
              await frame.copyTo(out, {format: "BGRX"});
              console.log(out.join());
              const spaced = new Uint8Array(20).fill(9);
              const layout = await frame.copyTo(spaced,
                {rect: {width: 1, height: 2}, layout: [{offset: 2, stride: 8}]});
              console.log(spaced.join(), JSON.stringify(layout));

              const init = {codedWidth: 2, codedHeight: 2, timestamp: 0};
              const show = async (format, data, more) => {
                const f = new VideoFrame(new Uint8Array(data), {...init, format, ...more});
                const o = new Uint8Array(f.allocationSize({format: "RGBA"}));
                await f.copyTo(o, {format: "RGBA"});
                return [f.format, f.allocationSize(), [...o.slice(0, 4)]].join();
              };
              console.log(await show("I420", [235, 16, 16, 16, 128, 128]));
              console.log(await show("NV12", [63, 63, 63, 63, 102, 240]));
              console.log(await show("I422", [63, 63, 63, 63, 102, 102, 240, 240]));
              console.log(await show("I444", [63, 0, 0, 0, 102, 0, 0, 0, 240, 0, 0, 0]));
              console.log(await show("I420A", [235, 16, 16, 16, 128, 128, 7, 0, 0, 0]));
              console.log(await show("I420A", [235, 16, 16, 16, 128, 128, 7, 0, 0, 0], {alpha: "discard"}));

              const make = more => () => new VideoFrame(rgba,
                {format: "RGBA", codedWidth: 4, codedHeight: 2, timestamp: 0, ...more});
              console.log([
                {timestamp: undefined}, {format: "RGB"}, {codedWidth: 0}, {codedHeight: 3},
                {visibleRect: {x: 3, y: 0, width: 2, height: 1}}, {displayWidth: 4},
                {layout: [{offset: 0, stride: 8}]}, {layout: []}, {},
              ].map(more => name(make(more))).join());
              const chroma = {...init, format: "I420"};
              console.log(name(() => new VideoFrame(new Uint8Array(6),
                {...chroma, visibleRect: {x: 1, y: 0, width: 1, height: 1}})),
                name(() => new VideoFrame(new Uint8Array(16), {...chroma,
                  layout: [{offset: 0, stride: 2}, {offset: 3, stride: 1}, {offset: 8, stride: 1}]})),
                name(() => new VideoFrame({}, {timestamp: 0})));

              const copy = new VideoFrame(frame, {timestamp: 9, alpha: "discard"});
              frame.close();
              console.log(frame.format, frame.codedWidth, frame.timestamp, name(() => frame.clone()),
                await frame.copyTo(out).catch(e => e.name), copy.format, copy.timestamp, copy.visibleRect.width);
              console.log(JSON.stringify(copy.colorSpace),
                JSON.stringify(new VideoColorSpace({matrix: "bt709"})),
                name(() => new VideoColorSpace({matrix: "x"})));
            })().catch(e => console.log("failed", e.name, e.message));
            "#,
        )
        .expect("frame script");
    runtime.advance_time(20).expect("frame promises settle");
    assert_eq!(
        runtime.logs(),
        &[
            "4 2 1 20,21,22,23,24,25,26,27",
            "22,21,20,255,26,25,24,255",
            "9,9,0,1,2,3,9,9,9,9,16,17,18,19,9,9,9,9,9,9 [{\"offset\":2,\"stride\":8}]",
            "I420,6,255,255,255,255",
            "NV12,6,255,1,0,255",
            "I422,8,255,1,0,255",
            "I444,12,255,1,0,255",
            "I420A,10,255,255,255,7",
            "I420,6,255,255,255,255",
            "TypeError,TypeError,TypeError,TypeError,TypeError,TypeError,TypeError,TypeError,ok",
            "TypeError TypeError TypeError",
            "null 0 5 InvalidStateError InvalidStateError RGBX 9 2",
            "{\"fullRange\":true,\"matrix\":\"rgb\",\"primaries\":\"bt709\",\"transfer\":\"iec61966-2-1\"} {\"fullRange\":null,\"matrix\":\"bt709\",\"primaries\":null,\"transfer\":null} TypeError",
        ]
    );
}

#[cfg(feature = "webcodecs")]
#[test]
fn video_frames_take_canvas_pictures_and_refuse_empty_ones() {
    let document = Document::parse("<p></p>").expect("document");
    let mut runtime = ScriptRuntime::new(Rc::new(RefCell::new(document)));
    runtime
        .execute(
            r#"
            const name = f => { try { f(); return "ok" } catch (e) { return e.name } };
            (async () => {
              const canvas = document.createElement("canvas");
              canvas.width = 4; canvas.height = 2;
              const context = canvas.getContext("2d");
              context.fillStyle = "lime"; context.fillRect(0, 0, 2, 2);
              const frame = new VideoFrame(canvas, {timestamp: 1});
              const read = async f => {
                const out = new Uint8Array(f.allocationSize()); await f.copyTo(out);
                return f.format + ":" + [...out.slice(0, 4), ...out.slice(8, 12)];
              };
              console.log(await read(frame));
              console.log(await read(new VideoFrame(canvas, {timestamp: 1, alpha: "discard"})));
              const solid = new OffscreenCanvas(4, 2); solid.getContext("2d", {alpha: false});
              console.log((new VideoFrame(solid, {timestamp: 1})).format);
              console.log(await read(new VideoFrame(new OffscreenCanvas(4, 2), {timestamp: 1})));

              const big = document.createElement("canvas"); big.width = 8; big.height = 8;
              const draw = big.getContext("2d");
              draw.drawImage(new VideoFrame(frame, {visibleRect: {x: 0, y: 0, width: 2, height: 2},
                displayWidth: 8, displayHeight: 6}), 0, 0);
              console.log(draw.getImageData(7, 5, 1, 1).data.join(), draw.getImageData(7, 7, 1, 1).data.join());
              canvas.width = 0;
              console.log(name(() => new VideoFrame(canvas, {timestamp: 1})),
                name(() => new VideoFrame(document.createElement("img"), {timestamp: 1})),
                name(() => new VideoFrame(document.createElement("video"))),
                name(() => new VideoFrame(document.createElement("div"), {timestamp: 1})));
            })().catch(e => console.log("failed", e.name, e.message));
            "#,
        )
        .expect("picture script");
    runtime.advance_time(20).expect("picture promises settle");
    assert_eq!(
        runtime.logs(),
        &[
            "BGRA:0,255,0,255,0,0,0,0",
            "BGRX:0,255,0,255,0,0,0,255",
            "BGRX",
            "BGRA:0,0,0,0,0,0,0,0",
            "0,255,0,255 0,0,0,0",
            "InvalidStateError InvalidStateError InvalidStateError TypeError",
        ]
    );
}

#[test]
fn highlights_hold_ranges_and_check_what_they_are_given() {
    let document = Document::parse("<p id=p>hello <b>world</b></p>").expect("document");
    let mut runtime = ScriptRuntime::new(Rc::new(RefCell::new(document)));
    runtime
        .execute(
            r#"
            const p = document.getElementById("p"), text = p.firstChild, all = CSS.highlights;
            const said = f => { try { return String(f()); } catch (e) { return e.name + ": " + e.message; } };
            const range = new Range(); range.setStart(text, 0); range.setEnd(text, 5);
            const flat = new StaticRange({startContainer: text, startOffset: 1, endContainer: p.lastChild.firstChild, endOffset: 99});
            console.log(range instanceof AbstractRange, flat instanceof AbstractRange, flat.collapsed, flat.endOffset, range.startContainer === text);
            const h = new Highlight(range, flat);
            console.log(h.size, h.priority, h.type, String(h), h.add(range) === h, h.size, h.delete(flat), h.delete(flat), [...h][0] === range);
            h.priority = 3.7; h.type = "spelling-error"; h.type = "bad";
            console.log(h.priority, h.type);
            console.log(all.set("a", h) === all, all.size, all.get("a") === h, all.get("z"), [...all][0][0], all === CSS.highlights);
            console.log(CSS.supports("selector(::highlight(a))"), CSS.supports("selector(::highlight)"), CSS.supports("selector(::highlight(a b))"), CSS.supports("selector(::highlight(*))"));
            console.log(said(() => h.add(1)));
            console.log(said(() => all.set("x", 1)));
            console.log(said(() => new Highlight(range, {})));
            console.log(said(() => Highlight()));
            console.log(said(() => new HighlightRegistry()));
            console.log(said(() => new AbstractRange()));
            console.log(said(() => new Node()), said(() => new AudioNode()), said(() => new AbortSignal()));
            console.log(said(() => new StaticRange()));
            console.log(said(() => new StaticRange({startOffset: 1, endContainer: text, endOffset: 2})));
            console.log(said(() => { const a = document.createAttribute("q"); return new StaticRange({startContainer: a, startOffset: 0, endContainer: a, endOffset: 0}); }));
            "#,
        )
        .expect("highlight script");
    assert_eq!(
        runtime.logs(),
        &[
            "true true false 99 true",
            "2 0 highlight [object Highlight] true 2 true false true",
            "3 spelling-error",
            "true 1 true undefined a true",
            "true false false false",
            "TypeError: Failed to execute 'add' on 'Highlight': parameter 1 is not of type 'AbstractRange'.",
            "TypeError: Failed to execute 'set' on 'HighlightRegistry': parameter 2 is not of type 'Highlight'.",
            "TypeError: Failed to construct 'Highlight': parameter 2 is not of type 'AbstractRange'.",
            "TypeError: Failed to construct 'Highlight': Please use the 'new' operator, this DOM object constructor cannot be called as a function.",
            "TypeError: Failed to construct 'HighlightRegistry': Illegal constructor",
            "TypeError: Failed to construct 'AbstractRange': Illegal constructor",
            "TypeError: Failed to construct 'Node': Illegal constructor TypeError: Failed to construct 'AudioNode': Illegal constructor TypeError: Failed to construct 'AbortSignal': Illegal constructor",
            "TypeError: Failed to construct 'StaticRange': 1 argument required, but only 0 present.",
            "TypeError: Failed to construct 'StaticRange': Failed to read the 'startContainer' property from 'StaticRangeInit': Required member is undefined.",
            "InvalidNodeTypeError: Failed to construct 'StaticRange': Neither startContainer nor endContainer can be a DocumentType or Attribute node.",
        ]
    );
}

#[test]
fn a_named_function_expression_knows_itself_however_it_is_called() {
    check(&[
        (
            "recursion once compiled",
            "let f = function g(n) { return n < 2 ? n : g(n - 1) + g(n - 2); }; for (let i = 0; i < 40; i++) f(8); console.log(f(15), typeof g)",
            "610 undefined",
        ),
        (
            "bound, called, applied, constructed and called back",
            r#"
            const f = function g(a) { return g === f ? a : "wrong " + a; };
            const bound = f.bind(null, 1);
            const Made = function M() { this.same = M === Made; };
            let out = [];
            for (let i = 0; i < 60; i++) out = [bound(), f.call(0, 2), f.apply(0, [3]), Reflect.apply(f, 0, [4]), new Made().same, [5, 6].map(f), [7].map(bound), new (Made.bind(null))().same];
            console.log(out.join());
            "#,
            "1,2,3,4,true,5,6,1,true",
        ),
        (
            "seen from a closure, a generator, an async function and an eval inside",
            r#"
            const a = function g() { return () => g; };
            const b = function* g() { yield g; };
            const c = async function g() { await 0; return g === c; };
            const d = function g() { return (() => eval("g"))(); };
            const e = function g() { return eval("g"); };
            const k = function g() { return eval("var g = 1; g"); };
            for (let i = 0; i < 40; i++) if (a()() !== a || b().next().value !== b || d() !== d || e() !== e || k() !== 1) throw i;
            c().then(v => console.log(v));
            "#,
            "true",
        ),
        (
            "given way to a parameter, a var, a let, a function and a block function",
            r#"
            const all = [
                function g(g) { return g; }, function g() { var g; return g; }, function g() { let g = 2; return g; },
                function g() { return typeof g; function g() {} }, function g() { { function g() { return 3; } } return g(); },
                function g(a = g) { var g; return typeof a; }, function g({ g }) { return g; }, function g(...g) { return g.length; },
                function g(a = typeof g) { return a; }, function arguments() { return typeof arguments; },
            ];
            console.log(all.map(f => f({ g: 4 })).map(v => typeof v == "object" ? "object" : String(v)).join());
            console.log(all[5](), all[8]());
            "#,
            "object,undefined,2,function,3,object,4,1,object,object\nfunction function",
        ),
        (
            "never written",
            r#"
            const loose = function g() { g = 1; g++; g += 2; return typeof g; };
            const strict = function g() { "use strict"; try { g = 1; } catch (e) { return e.name; } };
            for (let i = 0; i < 40; i++) loose(), strict();
            console.log(loose(), strict());
            "#,
            "function TypeError",
        ),
    ]);
}
