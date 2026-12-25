// GLSL ES 1.00 and 3.00 for WebGL: the preprocessor and lexer, the parser, a compiler that
// checks types while it builds a program, the program's steps and an interpreter for them, the
// same steps as machine code, and the machine both run on

mod code;
mod compile;
mod exec;
mod lex;
#[cfg(all(
    target_arch = "x86_64",
    any(target_os = "windows", target_os = "linux")
))]
mod native;
#[cfg(not(all(
    target_arch = "x86_64",
    any(target_os = "windows", target_os = "linux")
)))]
mod native {
    use super::code::{Program, Slots};
    use super::exec::Machine;

    pub(crate) enum Native {}

    impl Native {
        pub(crate) fn new(_: &Program, _: &Slots) -> Option<Native> {
            None
        }

        pub(crate) fn run(&self, _: &mut Machine) {
            match *self {}
        }
    }
}
mod parse;

pub(crate) use compile::{Base, Module, Stage, Ty, compile};
#[cfg(test)]
pub(crate) use exec::NoTextures;
use native::Native;

pub(crate) use exec::{LANES, Lanes, Lod, Machine, SamplerKind, Textures};

impl Module {
    // a machine with this module's memory as it is before main, or with uniforms set in it
    pub(crate) fn machine<'a>(
        &self,
        memory: &[u32],
        textures: &'a (dyn Textures + Sync),
    ) -> Machine<'a> {
        let mut machine = Machine {
            memory: compile::memory(memory, self.program.slots),
            textures,
            budget: TURNS,
        };
        self.program.run_once(&mut machine);
        machine
    }

    // runs main on the four lanes; the lanes left discarded come back
    pub(crate) fn run(&self, machine: &mut Machine) -> u8 {
        machine.budget = TURNS;
        match self
            .native
            .get_or_init(|| Native::new(&self.program, &self.kept))
        {
            Some(native) => native.run(machine),
            None => self.program.run(machine),
        }
        self.program
            .discarded
            .map_or(0, |slot| machine.lanes_set(slot))
    }
}

// how many turns of its loops a shader may take in one run
const TURNS: u64 = 1 << 22;

#[cfg(test)]
mod tests {
    use super::*;

    fn floats(machine: &Machine, slot: usize, count: usize, lane: usize) -> Vec<f32> {
        (0..count)
            .map(|index| machine.float(slot + index, lane))
            .collect()
    }

    // runs a fragment shader whose main writes gl_FragColor, returning lane 0's color
    fn fragment(source: &str) -> Vec<f32> {
        let module = compile(source, Stage::Fragment, &["GL_OES_standard_derivatives"])
            .unwrap_or_else(|log| panic!("{log}"));
        let textures = NoTextures;
        let mut machine = module.machine(&module.initial, &textures);
        module.run(&mut machine);
        floats(&machine, module.builtins["gl_FragColor"], 4, 0)
    }

    #[test]
    fn macros_hold_from_the_line_that_defines_them() {
        assert_eq!(
            fragment(
                "#define A 0.25\n#ifdef GL_ES // es\n#define in varying\n#endif\nin float unused;\n#if(__VERSION__ == 100)\nfloat a() { return A; }\n#endif\n#undef A\n#define A 0.5\n#ifdef GL_FRAGMENT_PRECISION_HIGH\nvoid main() { gl_FragColor = vec4(a(), A, 0.0, 1.0); }\n#endif"
            ),
            [0.25, 0.5, 0.0, 1.0]
        );
    }

    #[test]
    fn modf_splits_a_number_into_its_whole_part_and_fraction() {
        let module = compile(
            "#version 300 es\nprecision highp float; out vec4 color; void main() { vec3 whole; vec2 part = modf(vec2(2.75, -1.5), whole.zx); color = vec4(part, whole.zx); }",
            Stage::Fragment,
            &[],
        )
        .unwrap_or_else(|log| panic!("{log}"));
        let textures = NoTextures;
        let mut machine = module.machine(&module.initial, &textures);
        module.run(&mut machine);
        assert_eq!(
            floats(&machine, module.outputs[0].slot, 4, 2),
            [0.75, -0.5, 2.0, -1.0]
        );
    }

    #[test]
    fn shaders_compile_and_run_on_four_lanes() {
        let vertex = compile(
            "attribute vec2 position; uniform mat2 scale; varying vec2 uv; void main() { uv = position * 0.5 + 0.5; gl_Position = vec4(scale * position, 0.0, 1.0); }",
            Stage::Vertex,
            &[],
        )
        .expect("vertex shader compiles");
        let textures = NoTextures;
        let mut machine = vertex.machine(&vertex.initial, &textures);
        let position = vertex
            .inputs
            .iter()
            .find(|input| input.name == "position")
            .expect("an attribute")
            .slot;
        let scale = vertex
            .uniforms
            .iter()
            .find(|uniform| uniform.name == "scale")
            .expect("a uniform")
            .slot;
        for lane in 0..LANES {
            machine.set_float(position, lane, lane as f32);
            machine.set_float(position + 1, lane, 1.0);
            for (index, value) in [2.0, 0.0, 0.0, 3.0].iter().enumerate() {
                machine.set_float(scale + index, lane, *value);
            }
        }
        vertex.run(&mut machine);
        assert_eq!(
            floats(&machine, vertex.builtins["gl_Position"], 4, 3),
            [6.0, 3.0, 0.0, 1.0]
        );
        let uv = vertex
            .outputs
            .iter()
            .find(|output| output.name == "uv")
            .expect("a varying")
            .slot;
        assert_eq!(floats(&machine, uv, 2, 2), [1.5, 1.0]);

        assert_eq!(
            fragment(
                "precision mediump float;
                 struct Light { vec3 color; float power; };
                 float total(float values[3]) { float sum = 0.0; for (int i = 0; i < 3; i++) { sum += values[i]; } return sum; }
                 void grow(inout vec2 v, out float done) { v *= 2.0; done = 1.0; }
                 void main() {
                     Light light = Light(vec3(0.5, 0.25, 1.0), 2.0);
                     float values[3];
                     values[0] = 1.0; values[1] = 2.0; values[2] = 3.0;
                     vec2 v = vec2(1.0, 2.0);
                     float done;
                     grow(v, done);
                     int count = 0;
                     for (int i = 0; i < 10; i++) { if (i == 7) break; if (i - (i / 2) * 2 == 1) continue; count++; }
                     mat3 m = mat3(2.0);
                     vec3 c = m * light.color * light.power;
                     gl_FragColor = vec4(c.x, total(values) + v.y, float(count) + done, dot(v, v) > 19.0 ? 1.0 : 0.0);
                 }"
            ),
            [2.0, 10.0, 5.0, 1.0]
        );
        assert_eq!(
            fragment(
                "precision highp float;
                 const int N = 2 + 1;
                 vec3 table[N];
                 void main() {
                     table[0] = vec3(1.0); table[1] = vec3(2.0); table[2] = vec3(3.0);
                     int i = 1;
                     vec3 picked = table[i + 1];
                     vec4 color = vec4(picked.zyx, 0.0).wzyx;
                     color.xy = vec2(clamp(5.0, 0.0, 1.0), mix(0.0, 10.0, 0.25));
                     color.w = length(vec2(3.0, 4.0)) + step(0.5, 0.25) + smoothstep(0.0, 1.0, 0.5);
                     gl_FragColor = color;
                 }"
            ),
            [1.0, 2.5, 3.0, 5.5]
        );
        let version3 = compile(
            "#version 300 es
             precision highp float;
             precision highp int;
             out vec4 color;
             uniform Block { vec4 tint; };
             void main() {
                 uint bits = 0xF0u >> 4u;
                 int sum = 0;
                 switch (int(bits)) { case 15: sum = 3; case 16: sum += 1; break; default: sum = -1; }
                 mat2 m = inverse(mat2(2.0, 0.0, 0.0, 4.0));
                 color = vec4(float(bits), float(sum), m[1][1], determinant(mat2(1.0, 2.0, 3.0, 4.0))) + tint;
             }",
            Stage::Fragment,
            &[],
        )
        .unwrap_or_else(|log| panic!("{log}"));
        let textures = NoTextures;
        let mut machine = version3.machine(&version3.initial, &textures);
        version3.run(&mut machine);
        let color = version3
            .outputs
            .iter()
            .find(|output| output.name == "color")
            .expect("an output")
            .slot;
        assert_eq!(floats(&machine, color, 4, 0), [15.0, 4.0, 0.25, -2.0]);
    }

    #[test]
    fn lanes_diverge_discard_and_give_derivatives() {
        let module = compile(
            "#extension GL_OES_standard_derivatives : enable
             precision mediump float;
             varying vec2 uv;
             void main() {
                 if (uv.x > 0.5) { discard; }
                 float x = uv.x * 4.0;
                 for (float i = 0.0; i < 8.0; i += 1.0) { if (i >= uv.y) break; x += 1.0; }
                 gl_FragColor = vec4(x, dFdx(uv.x * 10.0), dFdy(uv.y), fwidth(uv.x));
             }",
            Stage::Fragment,
            &["GL_OES_standard_derivatives"],
        )
        .unwrap_or_else(|log| panic!("{log}"));
        let textures = NoTextures;
        let mut machine = module.machine(&module.initial, &textures);
        let uv = module.inputs[0].slot;
        // a quad: x grows to the right, y downward
        for (lane, (x, y)) in [(0.25, 1.0), (0.75, 2.0), (0.25, 3.0), (0.75, 5.0)]
            .iter()
            .enumerate()
        {
            machine.set_float(uv, lane, *x);
            machine.set_float(uv + 1, lane, *y);
        }
        let discarded = module.run(&mut machine);
        assert_eq!(discarded, 0b1010);
        let color = module.builtins["gl_FragColor"];
        assert_eq!(floats(&machine, color, 4, 0), [2.0, 5.0, 2.0, 0.5]);
        assert_eq!(floats(&machine, color, 1, 2), [4.0]);
    }

    #[test]
    fn machine_code_and_the_interpreter_agree() {
        let bodies = [
            // loops that break, continue, return and discard for some lanes
            "float x = 0.0; for (int i = 0; i < 9; i++) { if (i == int(a.x)) continue; if (float(i) > a.y) break; if (a.z > 3.0 && i == 5) discard; x += float(i); } c = vec4(x, turns(a.y), turns(a.z), float(sum(int(a.w))));",
            "int i = 0; float x = 1.0; do { x *= 1.5; i++; if (x > a.y + 4.0) break; } while (i < int(a.z)); while (x > 1.0) { x *= 0.5; if (x < a.x) continue; i++; } c = vec4(x, float(i), a.xy);",
            // cases that fall through, share a body, return and are missed
            "float x = a.y; for (int i = 0; i < 6; i++) { switch (int(a.x) + i) { case 0: x += 1.0; case 1: x += 2.0; break; case 2: case 3: x *= 1.5; if (x > 9.0) break; x -= 0.5; break; case 5: continue; default: x += 0.25; } x += 0.125; } c = vec4(x, kind(int(a.z)), kind(int(a.w)), 1.0);",
            // indexes that differ by lane, read and written
            "float t[5]; for (int i = 0; i < 5; i++) t[i] = float(i * i) + a.x; int k = clamp(int(a.y), 0, 4); t[k] += 10.0; mat3 m = mat3(a.xyz, a.yzw, a.zwx); m[k % 3][(k + 1) % 3] = 7.0; vec4 v = a; v[k % 4] -= 3.0; c = vec4(t[4 - k], dot(m * v.xyz, vec3(1.0)), v[(k + 2) % 4], t[k]);",
            // whole numbers, their conversions and their edges
            "int i = int(a.x * 1.0e10); uint u = uint(int(a.w)) * 2654435761u; ivec2 s = ivec2(a.xy * 100.0) << 3; c = vec4(float(i), float(u >> 7u), float(s.x / 7 % 5 ^ s.y), float((s.y & 255) | ~s.x)) + vec4(int(0.0 / (a.x - a.x)), 0, 0, 0); if (bool(i & 1) != (u > 7u)) c.x += float(-i / 3);",
            // comparisons and choices, with values that are not numbers
            "float n = sqrt(-1.0 - a.x * a.x); bvec4 b = lessThan(a, a.yzwx); c = vec4(min(n, a.x) + max(a.y, a.z), n < a.x ? 1.0 : 2.0, n != n ? 3.0 : 4.0, any(b) && !all(b) ? 5.0 : 6.0) + mix(a, a.wzyx, b); c = isnan(c.x) ? vec4(0.5, c.yzw) : c;",
            // functions of many values, enough to run out of registers
            "mat4 m = mat4(a, a.yzwx * 2.0, a.zwxy - 1.0, a.wxyz * a); mat4 n = inverse(m + mat4(5.0)) * transpose(m); vec3 r = reflect(normalize(a.xyz + 0.1), normalize(cross(a.yzx + 0.3, a.xyz))); c = n * a + vec4(r, determinant(m)) + smoothstep(0.0, 4.0, a) * fract(a * 1.3) + mod(a, 1.7) + pow(abs(a) + 0.1, vec4(1.3)) + vec4(floor(a.x), ceil(a.y), trunc(a.z * 0.7), round(a.w)); c += vec4(dFdx(a.x), dFdy(a.y), fwidth(a.zw)) + exp2(a * 0.1) * sin(a) - inversesqrt(a + 9.0);",
        ];
        let quads = [
            [[0.5, 1.5, 2.5, 3.5]; LANES],
            [
                [0.0, 1.0, 2.0, 3.0],
                [1.0, 8.0, 4.5, 1.0],
                [2.25, -3.0, 0.0, 5.0],
                [5.0, 4.0, 7.0, -2.0],
            ],
            [
                [-1.0, 6.5, 3.5, 2.0],
                [4.0, 4.0, 4.0, 4.0],
                [3.0, 2.0, 1.0, 0.0],
                [2.0, 9.0, 6.0, 7.0],
            ],
        ];
        for body in bodies {
            let source = format!(
                "#version 300 es
                 precision highp float; in vec4 a; out vec4 c;
                 float turns(float n) {{ float t = 0.0; for (int i = 0; i < 20; i++) {{ t += 0.5; if (t > n) return t * 2.0; }} return -t; }}
                 int sum(int n) {{ if (n <= 0) return -1; int s = 0; while (true) {{ s += n; if (--n == 0) return s; }} }}
                 float kind(int k) {{ switch (k) {{ case 0: return 10.0; case 1: k += 5; case 2: k++; break; case 4: return 20.0; }} return float(k); }}
                 void main() {{ {body} }}"
            );
            let module =
                compile(&source, Stage::Fragment, &[]).unwrap_or_else(|log| panic!("{log}"));
            let color = module.outputs[0].slot;
            let input = module.inputs[0].slot;
            let textures = NoTextures;
            let mut machine = module.machine(&module.initial, &textures);
            let mut interpreted = module.machine(&module.initial, &textures);
            for quad in quads {
                for machine in [&mut machine, &mut interpreted] {
                    for (lane, values) in quad.iter().enumerate() {
                        for (index, value) in values.iter().enumerate() {
                            machine.set_float(input + index, lane, *value);
                        }
                    }
                }
                let discarded = module.run(&mut machine);
                interpreted.budget = TURNS;
                module.program.run(&mut interpreted);
                let expected = module
                    .program
                    .discarded
                    .map_or(0, |slot| interpreted.lanes_set(slot));
                assert_eq!(discarded, expected, "{body}");
                for lane in (0..LANES).filter(|lane| discarded >> lane & 1 == 0) {
                    let bits = |machine: &Machine| {
                        floats(machine, color, 4, lane)
                            .iter()
                            .map(|value| (!value.is_nan()).then_some(value.to_bits()))
                            .collect::<Vec<_>>()
                    };
                    assert_eq!(bits(&machine), bits(&interpreted), "lane {lane}: {body}");
                }
            }
        }
    }

    #[test]
    fn a_runaway_shader_is_stopped() {
        assert_eq!(
            fragment(
                "void main() { gl_FragColor = vec4(0.5); for (float i = 0.0; i < 1.0; i += 0.0) { gl_FragColor.x = 0.25; } }"
            ),
            [0.25, 0.5, 0.5, 0.5]
        );
    }

    #[test]
    fn errors_name_the_line_and_problem() {
        let fail = |source: &str| {
            compile(source, Stage::Fragment, &[])
                .err()
                .unwrap_or_default()
        };
        assert!(
            fail("void main() { float x = 1; }").contains("cannot convert from 'int' to 'float'")
        );
        assert!(fail("void main() {\n gl_FragColor = vec4(y); }").starts_with("ERROR: 0:2:"));
        assert!(fail("void main() { vec2 v; v.xz = vec2(1.0); }").contains("out of range"));
        assert!(fail("uniform float u; void main() { u = 1.0; }").contains("l-value"));
        assert!(fail("void f() {}").contains("'main'"));
        assert!(fail("#if 1\nvoid main() {}").contains("unterminated"));
        assert!(compile("#define SCALE(x) (x * 2.0)\nprecision mediump float; void main() { gl_FragColor = vec4(SCALE(0.5)); }", Stage::Fragment, &[]).is_ok());
    }

    #[test]
    fn builtins_count_as_used_only_where_named() {
        let source = |body: &str| {
            format!(
                "#version 300 es\nprecision highp float;\nout vec4 c;\n#ifdef NEVER\nvoid f() {{ gl_FragDepth = 0.5; }}\n#endif\nvoid main() {{ c = vec4(1.0); {body} }}"
            )
        };
        let skipped =
            compile(&source(""), Stage::Fragment, &[]).unwrap_or_else(|log| panic!("{log}"));
        assert!(!skipped.used_builtins.contains(&"gl_FragDepth"));
        let written = compile(&source("gl_FragDepth = 0.25;"), Stage::Fragment, &[])
            .unwrap_or_else(|log| panic!("{log}"));
        assert!(written.used_builtins.contains(&"gl_FragDepth"));
    }
}
