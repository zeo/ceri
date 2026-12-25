// what compiled shaders run on: every value has four lanes, one per invocation of a 2x2 quad,
// so derivatives are differences between lanes; memory is an array of slots, each a 32-bit word
// for every lane

pub(crate) const LANES: usize = 4;
pub(crate) const ALL: u8 = 0b1111;

// what texture functions read through, which the rendering pipeline provides
pub(crate) trait Textures {
    // a texel lookup per lane: the texture unit, the sampler's dimensionality, coordinates and
    // an explicit level of detail when given, else the level from the lanes' derivatives
    fn sample(
        &self,
        unit: u32,
        kind: SamplerKind,
        coords: &[[f32; 4]; LANES],
        lod: Lod,
        out: &mut [[f32; 4]; LANES],
    );
    fn fetch(&self, unit: u32, kind: SamplerKind, coords: [i32; 4], level: i32) -> [f32; 4];
    fn size(&self, unit: u32, kind: SamplerKind, level: i32) -> [i32; 3];
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub(crate) enum SamplerKind {
    Two,
    Cube,
    Three,
    TwoArray,
    TwoShadow,
    CubeShadow,
    TwoArrayShadow,
}

#[derive(Clone, Copy, Debug)]
pub(crate) enum Lod {
    // from derivatives, with a bias
    Implicit(f32),
    Explicit([f32; LANES]),
    // explicit gradients: d(coords)/dx and d(coords)/dy per lane
    Gradient([[f32; 3]; LANES], [[f32; 3]; LANES]),
}

pub(crate) struct NoTextures;

impl Textures for NoTextures {
    fn sample(
        &self,
        _: u32,
        _: SamplerKind,
        _: &[[f32; 4]; LANES],
        _: Lod,
        out: &mut [[f32; 4]; LANES],
    ) {
        *out = [[0.0, 0.0, 0.0, 1.0]; LANES];
    }

    fn fetch(&self, _: u32, _: SamplerKind, _: [i32; 4], _: i32) -> [f32; 4] {
        [0.0, 0.0, 0.0, 1.0]
    }

    fn size(&self, _: u32, _: SamplerKind, _: i32) -> [i32; 3] {
        [0, 0, 0]
    }
}

// the words of a slot, one per lane, aligned as vector instructions want them
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
#[repr(C, align(16))]
pub(crate) struct Lanes(pub(crate) [u32; LANES]);

pub(crate) struct Machine<'a> {
    pub(crate) memory: Vec<Lanes>,
    pub(crate) textures: &'a (dyn Textures + Sync),
    // turns of loops left to run before a runaway shader is stopped
    pub(crate) budget: u64,
}

impl Machine<'_> {
    #[inline]
    pub(crate) fn get(&self, slot: usize, lane: usize) -> u32 {
        self.memory[slot].0[lane]
    }

    #[inline]
    pub(crate) fn set(&mut self, slot: usize, lane: usize, value: u32) {
        self.memory[slot].0[lane] = value;
    }

    #[inline]
    pub(crate) fn float(&self, slot: usize, lane: usize) -> f32 {
        f32::from_bits(self.get(slot, lane))
    }

    #[inline]
    pub(crate) fn set_float(&mut self, slot: usize, lane: usize, value: f32) {
        self.set(slot, lane, value.to_bits());
    }

    // the lanes whose word is not zero
    pub(crate) fn lanes_set(&self, slot: usize) -> u8 {
        let words = self.memory[slot].0;
        (0..LANES).fold(0, |mask, lane| mask | u8::from(words[lane] != 0) << lane)
    }
}
