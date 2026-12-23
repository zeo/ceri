// the few header fields videotoolbox leaves to its caller

use super::super::MediaCodec;

struct Bits {
    data: Vec<u8>,
    at: usize,
}

impl Bits {
    // a nal's payload without its emulation prevention bytes
    fn payload(nal: &[u8]) -> Self {
        let mut data = Vec::with_capacity(nal.len());
        let mut zeros = 0;
        for &byte in nal {
            if byte == 3 && zeros >= 2 {
                zeros = 0;
                continue;
            }
            zeros = if byte == 0 { zeros + 1 } else { 0 };
            data.push(byte);
        }
        Self { data, at: 0 }
    }

    fn take(&mut self, count: usize) -> Option<u32> {
        let mut value = 0;
        for _ in 0..count {
            let byte = *self.data.get(self.at / 8)?;
            value = (value << 1) | u32::from((byte >> (7 - self.at % 8)) & 1);
            self.at += 1;
        }
        Some(value)
    }

    fn flag(&mut self) -> Option<bool> {
        Some(self.take(1)? == 1)
    }

    fn golomb(&mut self) -> Option<u32> {
        let mut zeros = 0;
        while !self.flag()? {
            zeros += 1;
            if zeros > 31 {
                return None;
            }
        }
        Some((1 << zeros) - 1 + self.take(zeros)?)
    }

    fn signed(&mut self) -> Option<i32> {
        let value = self.golomb()? as i32;
        Some(match value % 2 {
            0 => -(value / 2),
            _ => value / 2 + 1,
        })
    }
}

// how many frames can wait for one shown before them; none when the stream does not say
pub(super) fn reorder_depth(codec: MediaCodec, sets: &[Vec<u8>]) -> Option<usize> {
    let find = |kind: fn(u8) -> bool| sets.iter().find(|set| kind(set[0]));
    match codec {
        MediaCodec::H264 => h264_depth(find(|head| head & 31 == 7)?),
        MediaCodec::Hevc => hevc_depth(find(|head| (head >> 1) & 63 == 33)?),
        _ => Some(0),
    }
}

fn h264_depth(sps: &[u8]) -> Option<usize> {
    let mut bits = Bits::payload(sps);
    bits.take(8)?;
    let profile = bits.take(8)?;
    // baseline has no b slices
    if profile == 66 {
        return Some(0);
    }
    bits.take(16)?;
    bits.golomb()?;
    if matches!(
        profile,
        100 | 110 | 122 | 244 | 44 | 83 | 86 | 118 | 128 | 138 | 139 | 134 | 135
    ) {
        let chroma = bits.golomb()?;
        if chroma == 3 {
            bits.flag()?;
        }
        bits.golomb()?;
        bits.golomb()?;
        bits.flag()?;
        if bits.flag()? {
            for list in 0..if chroma == 3 { 12 } else { 8 } {
                if bits.flag()? {
                    skip_scaling_list(&mut bits, if list < 6 { 16 } else { 64 })?;
                }
            }
        }
    }
    bits.golomb()?;
    match bits.golomb()? {
        0 => {
            bits.golomb()?;
        }
        1 => {
            bits.flag()?;
            bits.signed()?;
            bits.signed()?;
            for _ in 0..bits.golomb()?.min(255) {
                bits.signed()?;
            }
        }
        // the third order type shows frames as they are decoded
        _ => return Some(0),
    }
    bits.golomb()?;
    bits.flag()?;
    bits.golomb()?;
    bits.golomb()?;
    if !bits.flag()? {
        bits.flag()?;
    }
    bits.flag()?;
    if bits.flag()? {
        for _ in 0..4 {
            bits.golomb()?;
        }
    }
    if !bits.flag()? {
        return None;
    }
    if bits.flag()? && bits.take(8)? == 255 {
        bits.take(32)?;
    }
    if bits.flag()? {
        bits.flag()?;
    }
    if bits.flag()? {
        bits.take(4)?;
        if bits.flag()? {
            bits.take(24)?;
        }
    }
    if bits.flag()? {
        bits.golomb()?;
        bits.golomb()?;
    }
    if bits.flag()? {
        bits.take(32)?;
        bits.take(32)?;
        bits.flag()?;
    }
    let mut timed = false;
    for _ in 0..2 {
        if bits.flag()? {
            timed = true;
            let count = bits.golomb()?.min(31);
            bits.take(8)?;
            for _ in 0..=count {
                bits.golomb()?;
                bits.golomb()?;
                bits.flag()?;
            }
            bits.take(20)?;
        }
    }
    if timed {
        bits.flag()?;
    }
    bits.flag()?;
    if !bits.flag()? {
        return None;
    }
    bits.flag()?;
    for _ in 0..4 {
        bits.golomb()?;
    }
    Some(bits.golomb()?.min(16) as usize)
}

fn skip_scaling_list(bits: &mut Bits, size: usize) -> Option<()> {
    let (mut last, mut next) = (8, 8);
    for _ in 0..size {
        if next != 0 {
            next = (last + bits.signed()?).rem_euclid(256);
        }
        if next != 0 {
            last = next;
        }
    }
    Some(())
}

fn hevc_depth(sps: &[u8]) -> Option<usize> {
    let mut bits = Bits::payload(sps);
    bits.take(16 + 4)?;
    let layers = bits.take(3)? as usize;
    bits.flag()?;
    for _ in 0..3 {
        bits.take(32)?;
    }
    let mut present = Vec::new();
    if layers > 0 {
        for layer in 0..8 {
            let flags = (bits.flag()?, bits.flag()?);
            if layer < layers {
                present.push(flags);
            }
        }
    }
    for (profile, level) in present {
        if profile {
            bits.take(32)?;
            bits.take(32)?;
            bits.take(24)?;
        }
        if level {
            bits.take(8)?;
        }
    }
    bits.golomb()?;
    if bits.golomb()? == 3 {
        bits.flag()?;
    }
    bits.golomb()?;
    bits.golomb()?;
    if bits.flag()? {
        for _ in 0..4 {
            bits.golomb()?;
        }
    }
    for _ in 0..3 {
        bits.golomb()?;
    }
    let mut depth = 0;
    for _ in 0..if bits.flag()? { layers + 1 } else { 1 } {
        bits.golomb()?;
        depth = bits.golomb()?;
        bits.golomb()?;
    }
    Some(depth.min(16) as usize)
}

// the size in a vp9 key frame's header
pub(super) fn vp9_size(frame: &[u8]) -> Option<(u32, u32)> {
    let mut bits = Bits {
        data: frame.get(..frame.len().min(16))?.to_vec(),
        at: 0,
    };
    bits.take(2)?;
    let profile = bits.take(1)? | (bits.take(1)? << 1);
    if profile == 3 {
        bits.flag()?;
    }
    // neither a frame shown again nor one that is not a key frame has a size
    if bits.flag()? || bits.flag()? {
        return None;
    }
    bits.take(2)?;
    if bits.take(24)? != 0x49_8342 {
        return None;
    }
    if profile >= 2 {
        bits.flag()?;
    }
    const RGB: u32 = 7;
    if bits.take(3)? != RGB {
        bits.flag()?;
        if profile % 2 == 1 {
            bits.take(3)?;
        }
    } else if profile % 2 == 1 {
        bits.flag()?;
    }
    Some((bits.take(16)? + 1, bits.take(16)? + 1))
}
