// the media decoders the desktop already has: media foundation on windows, avfoundation and
// videotoolbox on macos, ffmpeg or gstreamer on linux; the engine runs each reader on a media element's own decode or sound thread

use ceri_engine::{
    AudioChunk, AudioDecoderConfig, AudioEncoderConfig, AudioInfo, AudioPacketDecoder,
    AudioPacketEncoder, AudioReader, AudioSampleFormat, CodecCapabilities, CodecCapabilityDetail,
    CodecCapabilityMatrix, DecodedAudioData, DecodedVideoFrame, EncodedAudioChunk,
    EncodedAudioPacket, EncodedChunkKind, EncodedVideoChunk, EncodedVideoPacket,
    HardwareAcceleration, MediaCodec, MediaDecoder, MediaEncoder, MediaInfo, MediaSource,
    VideoDecoderConfig, VideoEncodeOptions, VideoEncoderConfig, VideoFrame, VideoPacketDecoder,
    VideoPacketEncoder, VideoReader,
};

#[derive(Default)]
pub(crate) struct DesktopVideo;

pub(crate) fn warm_gpu() {
    platform::warm_gpu();
}

impl MediaDecoder for DesktopVideo {
    fn open(&self, source: &MediaSource) -> Result<Box<dyn VideoReader>, String> {
        #[cfg(not(target_os = "windows"))]
        let source = &source.settled()?;
        Ok(Box::new(platform::Reader::open(source)?))
    }

    fn open_audio(&self, source: &MediaSource) -> Result<Box<dyn AudioReader>, String> {
        #[cfg(any(target_os = "windows", target_os = "macos"))]
        if let Some(reader) = source.open_ogg(self)? {
            return Ok(reader);
        }
        #[cfg(not(target_os = "windows"))]
        let source = &source.settled()?;
        Ok(Box::new(platform::Sound::open(source)?))
    }

    fn codec_capabilities(&self) -> CodecCapabilities {
        self.codec_capability_matrix().summary()
    }

    fn codec_capability_matrix(&self) -> CodecCapabilityMatrix {
        platform::codec_capability_matrix()
    }

    fn open_video_decoder(
        &self,
        config: &VideoDecoderConfig,
    ) -> Result<Box<dyn VideoPacketDecoder>, String> {
        platform::open_video_decoder(config)
    }

    #[cfg(target_os = "windows")]
    fn open_playback_decoder(
        &self,
        config: &VideoDecoderConfig,
    ) -> Result<Box<dyn VideoPacketDecoder>, String> {
        platform::open_playback_decoder(config)
    }

    fn open_audio_decoder(
        &self,
        config: &AudioDecoderConfig,
    ) -> Result<Box<dyn AudioPacketDecoder>, String> {
        platform::open_audio_decoder(config)
    }

    fn can_play(&self, mime_type: &str) -> &'static str {
        #[cfg(target_os = "windows")]
        let supports = platform::supports;
        #[cfg(not(target_os = "windows"))]
        let supports = |codec| self.codec_capabilities().supports(codec);
        ceri_engine::can_play_mime_with(mime_type, platform::TYPES, supports)
    }
}

impl MediaEncoder for DesktopVideo {
    fn encoder_capability_matrix(&self) -> CodecCapabilityMatrix {
        platform::encoder_capability_matrix()
    }

    fn open_video_encoder(
        &self,
        config: &VideoEncoderConfig,
    ) -> Result<Box<dyn VideoPacketEncoder>, String> {
        platform::open_video_encoder(config)
    }

    fn open_audio_encoder(
        &self,
        config: &AudioEncoderConfig,
    ) -> Result<Box<dyn AudioPacketEncoder>, String> {
        platform::open_audio_encoder(config)
    }
}

// converts iso/iec 14496-15 avcc extradata and length-prefixed samples into annex-b start-code streams
mod annexb {
    const START_CODE: [u8; 4] = [0, 0, 0, 1];

    pub(super) struct AvccConfig {
        pub(super) nal_len_size: usize,
        pub(super) param_sets: Vec<u8>,
    }

    pub(super) fn parse_avcc(desc: &[u8]) -> Result<AvccConfig, String> {
        if desc.len() < 7 || desc[0] != 1 {
            return Err("invalid avcC decoder description".to_string());
        }
        let nal_len_size = ((desc[4] & 0x03) + 1) as usize;
        let num_sps = (desc[5] & 0x1f) as usize;
        let mut cursor = 6usize;
        let mut param_sets = Vec::with_capacity(desc.len() + 16);
        for _ in 0..num_sps {
            let len_bytes = desc
                .get(cursor..cursor + 2)
                .ok_or_else(|| "truncated avcC sps length".to_string())?;
            let len = u16::from_be_bytes([len_bytes[0], len_bytes[1]]) as usize;
            cursor += 2;
            let sps = desc
                .get(cursor..cursor + len)
                .ok_or_else(|| "truncated avcC sps payload".to_string())?;
            cursor += len;
            if len > 0 {
                param_sets.extend_from_slice(&START_CODE);
                param_sets.extend_from_slice(sps);
            }
        }
        let num_pps = *desc
            .get(cursor)
            .ok_or_else(|| "truncated avcC pps count".to_string())? as usize;
        cursor += 1;
        for _ in 0..num_pps {
            let len_bytes = desc
                .get(cursor..cursor + 2)
                .ok_or_else(|| "truncated avcC pps length".to_string())?;
            let len = u16::from_be_bytes([len_bytes[0], len_bytes[1]]) as usize;
            cursor += 2;
            let pps = desc
                .get(cursor..cursor + len)
                .ok_or_else(|| "truncated avcC pps payload".to_string())?;
            cursor += len;
            if len > 0 {
                param_sets.extend_from_slice(&START_CODE);
                param_sets.extend_from_slice(pps);
            }
        }
        Ok(AvccConfig {
            nal_len_size,
            param_sets,
        })
    }

    pub(super) fn has_start_code(data: &[u8]) -> bool {
        data.starts_with(&[0, 0, 1]) || data.starts_with(&START_CODE)
    }

    pub(super) fn to_annexb(
        data: &[u8],
        avcc: Option<&AvccConfig>,
        keyframe: bool,
    ) -> Result<Vec<u8>, String> {
        let Some(avcc) = avcc else {
            return Ok(data.to_vec());
        };
        // four-byte avc lengths from 256 to 511 also begin with 00 00 01
        let mut out =
            Vec::with_capacity(data.len() + if keyframe { avcc.param_sets.len() } else { 0 } + 16);
        if keyframe && !avcc.param_sets.is_empty() {
            out.extend_from_slice(&avcc.param_sets);
        }
        let mut cursor = 0usize;
        while cursor < data.len() {
            let header = data
                .get(cursor..cursor + avcc.nal_len_size)
                .ok_or_else(|| "truncated avcC nal length prefix".to_string())?;
            let mut nal_len = 0usize;
            for &byte in header {
                nal_len = (nal_len << 8) | byte as usize;
            }
            cursor += avcc.nal_len_size;
            let nal = data
                .get(cursor..cursor + nal_len)
                .ok_or_else(|| "truncated avcC nal payload".to_string())?;
            cursor += nal_len;
            if nal_len > 0 {
                out.extend_from_slice(&START_CODE);
                out.extend_from_slice(nal);
            }
        }
        Ok(out)
    }
}

// synthesizes aac audio specific config / mf heaacwaveinfo user data and rfc 7845 opus head headers
mod audio_config {
    const AAC_RATES: [u32; 13] = [
        96_000, 88_200, 64_000, 48_000, 44_100, 32_000, 24_000, 22_050, 16_000, 12_000, 11_025,
        8_000, 7_350,
    ];

    pub(super) fn aac_specific_config(
        sample_rate: u32,
        channels: u32,
        description: Option<&[u8]>,
    ) -> Result<Vec<u8>, String> {
        if let Some(desc) = description
            && !desc.is_empty()
        {
            return Ok(desc.to_vec());
        }
        let ch_cfg: u8 = match channels {
            1..=6 => channels as u8,
            8 => 7,
            _ => {
                return Err(format!(
                    "unsupported channel count {channels} for synthesized aac config"
                ));
            }
        };
        let obj_type: u8 = 2; // aac-lc
        if let Some(idx) = AAC_RATES.iter().position(|&rate| rate == sample_rate) {
            let idx = idx as u8;
            Ok(vec![
                (obj_type << 3) | (idx >> 1),
                ((idx & 1) << 7) | (ch_cfg << 3),
            ])
        } else {
            // escape index 15 followed by 24-bit explicit sample rate and 4-bit channel config
            let mut bits: u64 = 0;
            bits = (bits << 5) | u64::from(obj_type);
            bits = (bits << 4) | 15;
            bits = (bits << 24) | u64::from(sample_rate & 0x00ff_ffff);
            bits = (bits << 4) | u64::from(ch_cfg);
            bits <<= 3;
            let bytes = bits.to_be_bytes();
            Ok(bytes[3..8].to_vec())
        }
    }

    #[cfg(target_os = "windows")]
    pub(super) fn build_aac_mf_user_data(
        sample_rate: u32,
        channels: u32,
        description: Option<&[u8]>,
    ) -> Result<Vec<u8>, String> {
        let asc = aac_specific_config(sample_rate, channels, description)?;
        // 12-byte heaacwaveinfo tail: payload=0 (raw), profile=0xfe (unspecified), struct=0, reserved=0
        let mut out = Vec::with_capacity(12 + asc.len());
        out.extend_from_slice(&0u16.to_le_bytes());
        out.extend_from_slice(&0x00feu16.to_le_bytes());
        out.extend_from_slice(&0u16.to_le_bytes());
        out.extend_from_slice(&0u16.to_le_bytes());
        out.extend_from_slice(&0u32.to_le_bytes());
        out.extend_from_slice(&asc);
        Ok(out)
    }

    pub(super) fn build_opus_head(
        sample_rate: u32,
        channels: u32,
        description: Option<&[u8]>,
    ) -> Result<Vec<u8>, String> {
        if let Some(desc) = description
            && desc.len() >= 19
            && desc.starts_with(b"OpusHead")
        {
            return Ok(desc.to_vec());
        }
        let ch = u8::try_from(channels)
            .ok()
            .filter(|&c| (1..=8).contains(&c))
            .ok_or_else(|| format!("unsupported opus channel count {channels}"))?;
        let mut out = Vec::with_capacity(19);
        out.extend_from_slice(b"OpusHead");
        out.push(1);
        out.push(ch);
        out.extend_from_slice(&0u16.to_le_bytes());
        out.extend_from_slice(&sample_rate.to_le_bytes());
        out.extend_from_slice(&0i16.to_le_bytes());
        out.push(0);
        Ok(out)
    }

    #[cfg(target_os = "windows")]
    pub(super) fn pcm16_le_to_f32(bytes: &[u8]) -> Vec<f32> {
        bytes
            .as_chunks::<2>()
            .0
            .iter()
            .map(|&pair| f32::from(i16::from_le_bytes(pair)) / 32768.0)
            .collect()
    }

    #[cfg(target_os = "windows")]
    pub(super) fn f32_to_pcm16_le(samples: &[f32]) -> Vec<u8> {
        let mut out = Vec::with_capacity(samples.len().saturating_mul(2));
        for &sample in samples {
            let clamped = if sample.is_finite() {
                sample.clamp(-1.0, 1.0)
            } else {
                0.0
            };
            let q = (clamped * 32767.0).round() as i16;
            out.extend_from_slice(&q.to_le_bytes());
        }
        out
    }

    pub(super) fn to_interleaved_f32(audio: &super::DecodedAudioData) -> Vec<f32> {
        let frames = audio.number_of_frames as usize;
        let channels = audio.number_of_channels as usize;
        match audio.format {
            super::AudioSampleFormat::F32 => audio.samples.clone(),
            super::AudioSampleFormat::F32Planar => {
                let mut interleaved = vec![0.0f32; frames * channels];
                for ch in 0..channels {
                    let base = ch * frames;
                    for frame in 0..frames {
                        interleaved[frame * channels + ch] =
                            audio.samples.get(base + frame).copied().unwrap_or(0.0);
                    }
                }
                interleaved
            }
        }
    }
}

// studio-range bt.601 bgra -> nv12 / yuv420p packers for hardware and software video encoders
#[cfg(not(target_os = "macos"))]
mod yuv_encode {
    #[inline]
    fn rgb_to_y(r: i32, g: i32, b: i32) -> u8 {
        (((66 * r + 129 * g + 25 * b + 128) >> 8) + 16).clamp(16, 235) as u8
    }

    #[inline]
    fn rgb_to_uv(r: i32, g: i32, b: i32) -> (u8, u8) {
        let u = (((-38 * r - 74 * g + 112 * b + 128) >> 8) + 128).clamp(16, 240) as u8;
        let v = (((112 * r - 94 * g - 18 * b + 128) >> 8) + 128).clamp(16, 240) as u8;
        (u, v)
    }

    #[cfg(target_os = "windows")]
    pub(super) fn bgra_to_nv12(bgra: &[u8], width: usize, height: usize) -> Vec<u8> {
        let y_len = width * height;
        let uv_len = width * (height / 2);
        let mut out = vec![0u8; y_len + uv_len];
        for y in 0..height {
            let row_src = y * width * 4;
            let row_y = y * width;
            for x in 0..width {
                let px = row_src + x * 4;
                let (b, g, r) = (bgra[px] as i32, bgra[px + 1] as i32, bgra[px + 2] as i32);
                out[row_y + x] = rgb_to_y(r, g, b);
            }
        }
        for cy in 0..(height / 2) {
            let y0 = cy * 2;
            let y1 = y0 + 1;
            let dst_row = y_len + cy * width;
            for cx in 0..(width / 2) {
                let x0 = cx * 2;
                let mut r_sum = 0i32;
                let mut g_sum = 0i32;
                let mut b_sum = 0i32;
                for yy in [y0, y1] {
                    for xx in [x0, x0 + 1] {
                        let px = (yy * width + xx) * 4;
                        b_sum += bgra[px] as i32;
                        g_sum += bgra[px + 1] as i32;
                        r_sum += bgra[px + 2] as i32;
                    }
                }
                let (u, v) = rgb_to_uv(r_sum >> 2, g_sum >> 2, b_sum >> 2);
                out[dst_row + cx * 2] = u;
                out[dst_row + cx * 2 + 1] = v;
            }
        }
        out
    }

    #[cfg(all(
        not(any(target_os = "windows", target_os = "macos")),
        target_pointer_width = "64"
    ))]
    #[allow(clippy::too_many_arguments)]
    pub(super) fn bgra_to_yuv420p_planes(
        bgra: &[u8],
        width: usize,
        height: usize,
        y_dst: &mut [u8],
        y_stride: usize,
        u_dst: &mut [u8],
        u_stride: usize,
        v_dst: &mut [u8],
        v_stride: usize,
    ) {
        for y in 0..height {
            let row_src = y * width * 4;
            let row_y = y * y_stride;
            for x in 0..width {
                let px = row_src + x * 4;
                let (b, g, r) = (bgra[px] as i32, bgra[px + 1] as i32, bgra[px + 2] as i32);
                y_dst[row_y + x] = rgb_to_y(r, g, b);
            }
        }
        for cy in 0..(height / 2) {
            let y0 = cy * 2;
            let y1 = y0 + 1;
            let row_u = cy * u_stride;
            let row_v = cy * v_stride;
            for cx in 0..(width / 2) {
                let x0 = cx * 2;
                let mut r_sum = 0i32;
                let mut g_sum = 0i32;
                let mut b_sum = 0i32;
                for yy in [y0, y1] {
                    for xx in [x0, x0 + 1] {
                        let px = (yy * width + xx) * 4;
                        b_sum += bgra[px] as i32;
                        g_sum += bgra[px + 1] as i32;
                        r_sum += bgra[px + 2] as i32;
                    }
                }
                let (u, v) = rgb_to_uv(r_sum >> 2, g_sum >> 2, b_sum >> 2);
                u_dst[row_u + cx] = u;
                v_dst[row_v + cx] = v;
            }
        }
    }
}

#[cfg(any(test, not(target_os = "macos")))]
mod nv12 {
    #[derive(Clone, Copy)]
    pub(super) struct Area {
        pub(super) left: u32,
        pub(super) top: u32,
        pub(super) width: u32,
        pub(super) height: u32,
    }

    #[derive(Clone, Copy)]
    pub(super) struct CpuUnpack {
        ly: i32,
        rv: i32,
        rb: i32,
        gu: i32,
        gv: i32,
        gb: i32,
        bu: i32,
        bb: i32,
    }

    impl CpuUnpack {
        pub(super) fn from_rows(rows: [[f32; 4]; 4]) -> Self {
            const SCALE: f32 = 16_384.0;
            const CHROMA: f32 = SCALE / 16.0;
            let bias = |offset: f32| (offset * 255.0 * SCALE).round() as i32 + (SCALE as i32 / 2);
            Self {
                ly: (rows[0][0] * SCALE).round() as i32,
                rv: (rows[0][2] * CHROMA).round() as i32,
                rb: bias(rows[0][3]),
                gu: (rows[1][1] * CHROMA).round() as i32,
                gv: (rows[1][2] * CHROMA).round() as i32,
                gb: bias(rows[1][3]),
                bu: (rows[2][1] * CHROMA).round() as i32,
                bb: bias(rows[2][3]),
            }
        }
    }

    pub(super) fn ycbcr_rows(
        kr: f32,
        kb: f32,
        studio: bool,
        shown: Area,
        surface: (u32, u32),
    ) -> [[f32; 4]; 4] {
        let kg = 1.0 - kr - kb;
        let (luma, chroma, black) = if studio {
            (255.0 / 219.0, 255.0 / 224.0, 16.0 / 255.0)
        } else {
            (1.0, 1.0, 0.0)
        };
        let row = |u: f32, v: f32| {
            [
                luma,
                u * chroma,
                v * chroma,
                -black * luma - 128.0 / 255.0 * chroma * (u + v),
            ]
        };
        [
            row(0.0, 2.0 * (1.0 - kr)),
            row(-2.0 * (1.0 - kb) * kb / kg, -2.0 * (1.0 - kr) * kr / kg),
            row(2.0 * (1.0 - kb), 0.0),
            [
                shown.left as f32,
                shown.top as f32,
                surface.0 as f32,
                surface.1 as f32,
            ],
        ]
    }

    // unpacks an nv12 buffer into bgra with centered-chroma bilinear sampling matching chromium
    pub(super) fn unpack_nv12(
        y_plane: &[u8],
        uv_plane: &[u8],
        pitch: usize,
        coded: (u32, u32),
        picture: Area,
        matrix: CpuUnpack,
    ) -> Result<Vec<u8>, String> {
        let (cw, ch) = ((coded.0 / 2) as usize, (coded.1 / 2) as usize);
        if cw == 0 || ch == 0 || pitch < coded.0 as usize {
            return Err("the nv12 frame is smaller than its picture".to_string());
        }
        let (left, top) = (picture.left as usize, picture.top as usize);
        let (width, height) = (picture.width as usize, picture.height as usize);
        if width == 0 || height == 0 {
            return Err("the nv12 frame has an empty picture".to_string());
        }
        if left + width > coded.0 as usize || top + height > coded.1 as usize {
            return Err("the picture aperture exceeds the nv12 surface".to_string());
        }
        let y_needed = (top + height - 1) * pitch + left + width;
        let max_cy = ((top + height - 1) / 2 + 1).min(ch - 1);
        let uv_needed = max_cy * pitch + cw * 2;
        if y_plane.len() < y_needed || uv_plane.len() < uv_needed {
            return Err("the nv12 buffer is truncated".to_string());
        }
        let mut bgra = vec![0u8; width * height * 4];
        let mut uv_row = vec![0u16; cw * 2];
        for row in 0..height {
            let sy = top + row;
            let cy0 = sy / 2;
            let cy1 = if sy & 1 == 0 {
                cy0.saturating_sub(1)
            } else {
                (cy0 + 1).min(ch - 1)
            };
            let uv0 = &uv_plane[cy0 * pitch..cy0 * pitch + cw * 2];
            let uv1 = &uv_plane[cy1 * pitch..cy1 * pitch + cw * 2];
            for i in 0..cw * 2 {
                uv_row[i] = u16::from(uv0[i]) * 3 + u16::from(uv1[i]);
            }
            let y_line = &y_plane[sy * pitch + left..sy * pitch + left + width];
            let out = &mut bgra[row * width * 4..(row + 1) * width * 4];
            for (col, (&y_byte, pixel)) in y_line
                .iter()
                .zip(out.as_chunks_mut::<4>().0.iter_mut())
                .enumerate()
            {
                let sx = left + col;
                let cx0 = sx / 2;
                let cx1 = if sx & 1 == 0 {
                    cx0.saturating_sub(1)
                } else {
                    (cx0 + 1).min(cw - 1)
                };
                let u16 = i32::from(uv_row[cx0 * 2]) * 3 + i32::from(uv_row[cx1 * 2]);
                let v16 = i32::from(uv_row[cx0 * 2 + 1]) * 3 + i32::from(uv_row[cx1 * 2 + 1]);
                let y_term = matrix.ly * i32::from(y_byte);
                let b = ((y_term + matrix.bu * u16 + matrix.bb) >> 14).clamp(0, 255) as u8;
                let g = ((y_term + matrix.gu * u16 + matrix.gv * v16 + matrix.gb) >> 14)
                    .clamp(0, 255) as u8;
                let r = ((y_term + matrix.rv * v16 + matrix.rb) >> 14).clamp(0, 255) as u8;
                pixel[0] = b;
                pixel[1] = g;
                pixel[2] = r;
                pixel[3] = 255;
            }
        }
        Ok(bgra)
    }

    // chromium's natural size: anamorphic pixels widen the picture, or make it taller
    pub(super) fn natural_size(width: u32, height: u32, aspect: (u32, u32)) -> (u32, u32) {
        let (across, down) = aspect;
        if across == 0 || down == 0 || across == down {
            (width, height)
        } else if across > down {
            (
                (u64::from(width) * u64::from(across) / u64::from(down)) as u32,
                height,
            )
        } else {
            (
                width,
                (u64::from(height) * u64::from(down) / u64::from(across)) as u32,
            )
        }
    }
}

#[cfg(any(test, not(target_os = "macos")))]
mod hdr {
    #[cfg_attr(target_os = "windows", allow(dead_code))]
    pub(super) const DEFAULT_PEAK_NITS: f32 = 1000.0;
    const SDR_WHITE_NITS: f32 = 203.0;

    #[cfg_attr(target_os = "windows", allow(dead_code))]
    #[derive(Clone, Copy, Debug, PartialEq, Eq)]
    pub(super) enum HdrTransfer {
        Pq,
        Hlg,
    }

    #[cfg_attr(target_os = "windows", allow(dead_code))]
    #[derive(Clone, Copy, Debug)]
    pub(super) struct HdrSpec {
        pub(super) kr: f32,
        pub(super) kb: f32,
        pub(super) studio: bool,
        pub(super) bt2020_primaries: bool,
        pub(super) transfer: HdrTransfer,
        pub(super) peak_nits: f32,
    }

    // smpte st 2094-50 reference white hermite log2 gain curve matching chromium's sdr tone map
    pub(super) fn sdr_curve(peak_nits: f32) -> [[f32; 4]; 9] {
        let mut curve = [[0.0; 4]; 9];
        let peak = if peak_nits.is_finite() && peak_nits > 0.0 {
            peak_nits
        } else {
            DEFAULT_PEAK_NITS
        };
        let headroom = (peak / SDR_WHITE_NITS).log2().min(6.0);
        if headroom.is_nan() || headroom <= 0.0 {
            return curve;
        }
        let white = 1.0 - 0.5 * (headroom / (1000.0f32 / SDR_WHITE_NITS).log2()).min(1.0);
        let kappa = 0.65;
        let (knee, top) = ((1.0, white), (headroom.exp2(), 1.0f32));
        let middle = (
            (1.0 - kappa) * knee.0 + kappa * knee.0 * top.1 / knee.1,
            (1.0 - kappa) * knee.1 + kappa * top.1,
        );
        let a = (
            knee.0 - 2.0 * middle.0 + top.0,
            knee.1 - 2.0 * middle.1 + top.1,
        );
        let b = (2.0 * (middle.0 - knee.0), 2.0 * (middle.1 - knee.1));
        for (index, point) in curve[..8].iter_mut().enumerate() {
            let t = index as f32 / 7.0;
            let x = knee.0 + t * (b.0 + t * a.0);
            let y = knee.1 + t * (b.1 + t * a.1);
            let slope = (2.0 * a.1 * t + b.1) / (2.0 * a.0 * t + b.0);
            *point = [
                x,
                (y / x).log2(),
                (x * slope - y) / (std::f32::consts::LN_2 * x * y),
                0.0,
            ];
        }
        curve[8][0] = 8.0;
        curve
    }

    #[cfg_attr(target_os = "windows", allow(dead_code))]
    fn eval_gain(curve: &[[f32; 4]; 9], x: f32) -> f32 {
        let count = curve[8][0] as usize;
        if count == 0 || x <= 0.0 {
            return 0.0;
        }
        let last = (count - 1).min(7);
        if x <= curve[0][0] {
            return curve[0][1];
        }
        if x >= curve[last][0] {
            return curve[last][1] + (curve[last][0] / x).log2();
        }
        let mut i = 0;
        for (j, point) in curve.iter().enumerate().take(last).skip(1) {
            if x >= point[0] {
                i = j;
            }
        }
        let a = curve[i];
        let b = curve[i + 1];
        let h = b[0] - a[0];
        let ma = a[2] * h;
        let mb = b[2] * h;
        let t = (x - a[0]) / h;
        let c3 = 2.0 * a[1] + ma - 2.0 * b[1] + mb;
        let c2 = -3.0 * a[1] + 3.0 * b[1] - 2.0 * ma - mb;
        ((c3 * t + c2) * t + ma) * t + a[1]
    }

    #[cfg_attr(target_os = "windows", allow(dead_code))]
    fn pq_eotf(v: f32) -> f32 {
        const M1: f32 = 2610.0 / 16_384.0;
        const M2: f32 = 2523.0 / 32.0;
        const C1: f32 = 3424.0 / 4096.0;
        const C2: f32 = 2413.0 / 128.0;
        const C3: f32 = 2392.0 / 128.0;
        let v = v.clamp(0.0, 1.0);
        if v <= 0.0 {
            return 0.0;
        }
        let e = v.powf(1.0 / M2);
        let num = (e - C1).max(0.0);
        let den = (C2 - C3 * e).max(1e-6);
        if num <= 0.0 {
            return 0.0;
        }
        (num / den).powf(1.0 / M1) * (10_000.0 / SDR_WHITE_NITS)
    }

    #[cfg_attr(target_os = "windows", allow(dead_code))]
    fn hlg_inv_oetf(v: f32) -> f32 {
        let v = v.clamp(0.0, 1.0);
        if v <= 0.5 {
            (v * v) / 3.0
        } else {
            (((v - 0.559_910_7) / 0.178_832_77).exp() + 0.284_668_92) / 12.0
        }
    }

    #[cfg_attr(target_os = "windows", allow(dead_code))]
    fn hlg_eotf_rgb(rgb: [f32; 3], peak_nits: f32) -> [f32; 3] {
        let s = [
            hlg_inv_oetf(rgb[0]),
            hlg_inv_oetf(rgb[1]),
            hlg_inv_oetf(rgb[2]),
        ];
        let ys = (0.2627 * s[0] + 0.6780 * s[1] + 0.0593 * s[2]).max(0.0);
        let peak = if peak_nits.is_finite() && peak_nits > 0.0 {
            peak_nits
        } else {
            DEFAULT_PEAK_NITS
        };
        let gamma = (1.2 + 0.42 * (peak / 1000.0).log10()).clamp(1.0, 1.5);
        let ootf = if ys > 0.0 { ys.powf(gamma - 1.0) } else { 0.0 };
        let scale = (peak / SDR_WHITE_NITS) * ootf;
        [s[0] * scale, s[1] * scale, s[2] * scale]
    }

    #[cfg_attr(target_os = "windows", allow(dead_code))]
    fn linear_to_srgb(v: f32) -> f32 {
        let v = v.clamp(0.0, 1.0);
        if v <= 0.0031308 {
            12.92 * v
        } else {
            1.055 * v.powf(1.0 / 2.4) - 0.055
        }
    }

    #[cfg_attr(target_os = "windows", allow(dead_code))]
    fn tone_map_rgb(rgb: [f32; 3], spec: HdrSpec, curve: &[[f32; 4]; 9]) -> [u8; 4] {
        let mut c = match spec.transfer {
            HdrTransfer::Pq => [pq_eotf(rgb[0]), pq_eotf(rgb[1]), pq_eotf(rgb[2])],
            HdrTransfer::Hlg => hlg_eotf_rgb(rgb, spec.peak_nits),
        };
        let max_rgb = c[0].max(c[1]).max(c[2]);
        if curve[8][0] > 0.5 && max_rgb > 0.0 {
            let scale = eval_gain(curve, max_rgb).exp2();
            c[0] *= scale;
            c[1] *= scale;
            c[2] *= scale;
        }
        if spec.bt2020_primaries {
            c = [
                1.660_491 * c[0] - 0.587_641 * c[1] - 0.072_85 * c[2],
                -0.124_55 * c[0] + 1.132_9 * c[1] - 0.008_349 * c[2],
                -0.018_151 * c[0] - 0.100_579 * c[1] + 1.118_73 * c[2],
            ];
        }
        [
            (linear_to_srgb(c[2]) * 255.0).round() as u8,
            (linear_to_srgb(c[1]) * 255.0).round() as u8,
            (linear_to_srgb(c[0]) * 255.0).round() as u8,
            255,
        ]
    }

    #[cfg_attr(target_os = "windows", allow(dead_code))]
    fn yuv_matrix(kr: f32, kb: f32) -> (f32, f32, f32, f32) {
        let kg = 1.0 - kr - kb;
        let rv = 2.0 * (1.0 - kr);
        let gu = -2.0 * (1.0 - kb) * kb / kg;
        let gv = -2.0 * (1.0 - kr) * kr / kg;
        let bu = 2.0 * (1.0 - kb);
        (rv, gu, gv, bu)
    }

    #[cfg_attr(target_os = "windows", allow(dead_code))]
    #[inline]
    fn read_u16_le(buf: &[u8], offset: usize) -> u16 {
        u16::from_le_bytes([buf[offset], buf[offset + 1]])
    }

    // unpacks planar 10-bit yuv420p10le (low 10 bits in u16) with hdr pq/hlg tone-mapping to bgra
    #[cfg_attr(target_os = "windows", allow(dead_code))]
    #[allow(clippy::too_many_arguments)]
    pub(super) fn unpack_yuv420p10le_hdr(
        y_plane: &[u8],
        y_stride: usize,
        u_plane: &[u8],
        u_stride: usize,
        v_plane: &[u8],
        v_stride: usize,
        (width, height): (u32, u32),
        spec: HdrSpec,
    ) -> Result<Vec<u8>, String> {
        let (w, h) = (width as usize, height as usize);
        if w == 0 || h == 0 {
            return Err("empty 10-bit hdr frame".to_string());
        }
        let (cw, ch) = (w.div_ceil(2), h.div_ceil(2));
        if y_stride < w * 2 || u_stride < cw * 2 || v_stride < cw * 2 {
            return Err("10-bit hdr stride is narrower than the plane".to_string());
        }
        let y_needed = (h - 1) * y_stride + w * 2;
        let uv_needed_u = (ch - 1) * u_stride + cw * 2;
        let uv_needed_v = (ch - 1) * v_stride + cw * 2;
        if y_plane.len() < y_needed || u_plane.len() < uv_needed_u || v_plane.len() < uv_needed_v {
            return Err("10-bit hdr buffer is truncated".to_string());
        }
        let (rv, gu, gv, bu) = yuv_matrix(spec.kr, spec.kb);
        let (y_off, y_scale, uv_scale) = if spec.studio {
            (64.0f32, 1.0 / 876.0f32, 1.0 / 896.0f32)
        } else {
            (0.0f32, 1.0 / 1023.0f32, 1.0 / 1023.0f32)
        };
        let curve = sdr_curve(spec.peak_nits);
        let mut bgra = vec![0u8; w * h * 4];
        let mut u_row = vec![0u32; cw];
        let mut v_row = vec![0u32; cw];
        for row in 0..h {
            let cy0 = (row / 2).min(ch - 1);
            let cy1 = if row & 1 == 0 {
                cy0.saturating_sub(1)
            } else {
                (cy0 + 1).min(ch - 1)
            };
            let u0 = &u_plane[cy0 * u_stride..cy0 * u_stride + cw * 2];
            let u1 = &u_plane[cy1 * u_stride..cy1 * u_stride + cw * 2];
            let v0 = &v_plane[cy0 * v_stride..cy0 * v_stride + cw * 2];
            let v1 = &v_plane[cy1 * v_stride..cy1 * v_stride + cw * 2];
            for cx in 0..cw {
                let off = cx * 2;
                u_row[cx] = u32::from(read_u16_le(u0, off) & 0x3ff) * 3
                    + u32::from(read_u16_le(u1, off) & 0x3ff);
                v_row[cx] = u32::from(read_u16_le(v0, off) & 0x3ff) * 3
                    + u32::from(read_u16_le(v1, off) & 0x3ff);
            }
            let y_line = &y_plane[row * y_stride..row * y_stride + w * 2];
            let out = &mut bgra[row * w * 4..(row + 1) * w * 4];
            for (col, pixel) in out.as_chunks_mut::<4>().0.iter_mut().enumerate() {
                let cx0 = (col / 2).min(cw - 1);
                let cx1 = if col & 1 == 0 {
                    cx0.saturating_sub(1)
                } else {
                    (cx0 + 1).min(cw - 1)
                };
                let y10 = f32::from(read_u16_le(y_line, col * 2) & 0x3ff);
                let u10 = (u_row[cx0] * 3 + u_row[cx1]) as f32 * (1.0 / 16.0);
                let v10 = (v_row[cx0] * 3 + v_row[cx1]) as f32 * (1.0 / 16.0);
                let y = (y10 - y_off) * y_scale;
                let cb = (u10 - 512.0) * uv_scale;
                let cr = (v10 - 512.0) * uv_scale;
                let rgb = [
                    (y + rv * cr).clamp(0.0, 1.0),
                    (y + gu * cb + gv * cr).clamp(0.0, 1.0),
                    (y + bu * cb).clamp(0.0, 1.0),
                ];
                *pixel = tone_map_rgb(rgb, spec, &curve);
            }
        }
        Ok(bgra)
    }

    // unpacks semi-planar 10-bit p010le (msb-aligned in u16) with hdr pq/hlg tone-mapping to bgra
    #[cfg_attr(target_os = "windows", allow(dead_code))]
    #[allow(clippy::too_many_arguments)]
    pub(super) fn unpack_p010le_hdr(
        y_plane: &[u8],
        y_stride: usize,
        uv_plane: &[u8],
        uv_stride: usize,
        (width, height): (u32, u32),
        spec: HdrSpec,
    ) -> Result<Vec<u8>, String> {
        let (w, h) = (width as usize, height as usize);
        if w == 0 || h == 0 {
            return Err("empty p010 hdr frame".to_string());
        }
        let (cw, ch) = (w.div_ceil(2), h.div_ceil(2));
        if y_stride < w * 2 || uv_stride < cw * 4 {
            return Err("p010 hdr stride is narrower than the plane".to_string());
        }
        let y_needed = (h - 1) * y_stride + w * 2;
        let uv_needed = (ch - 1) * uv_stride + cw * 4;
        if y_plane.len() < y_needed || uv_plane.len() < uv_needed {
            return Err("p010 hdr buffer is truncated".to_string());
        }
        let (rv, gu, gv, bu) = yuv_matrix(spec.kr, spec.kb);
        let (y_off, y_scale, uv_scale) = if spec.studio {
            (64.0f32, 1.0 / 876.0f32, 1.0 / 896.0f32)
        } else {
            (0.0f32, 1.0 / 1023.0f32, 1.0 / 1023.0f32)
        };
        let curve = sdr_curve(spec.peak_nits);
        let mut bgra = vec![0u8; w * h * 4];
        let mut uv_row = vec![0u32; cw * 2];
        for row in 0..h {
            let cy0 = (row / 2).min(ch - 1);
            let cy1 = if row & 1 == 0 {
                cy0.saturating_sub(1)
            } else {
                (cy0 + 1).min(ch - 1)
            };
            let uv0 = &uv_plane[cy0 * uv_stride..cy0 * uv_stride + cw * 4];
            let uv1 = &uv_plane[cy1 * uv_stride..cy1 * uv_stride + cw * 4];
            for (i, slot) in uv_row.iter_mut().enumerate() {
                let off = i * 2;
                *slot = u32::from(read_u16_le(uv0, off) >> 6) * 3
                    + u32::from(read_u16_le(uv1, off) >> 6);
            }
            let y_line = &y_plane[row * y_stride..row * y_stride + w * 2];
            let out = &mut bgra[row * w * 4..(row + 1) * w * 4];
            for (col, pixel) in out.as_chunks_mut::<4>().0.iter_mut().enumerate() {
                let cx0 = (col / 2).min(cw - 1);
                let cx1 = if col & 1 == 0 {
                    cx0.saturating_sub(1)
                } else {
                    (cx0 + 1).min(cw - 1)
                };
                let y10 = f32::from(read_u16_le(y_line, col * 2) >> 6);
                let u10 = (uv_row[cx0 * 2] * 3 + uv_row[cx1 * 2]) as f32 * (1.0 / 16.0);
                let v10 = (uv_row[cx0 * 2 + 1] * 3 + uv_row[cx1 * 2 + 1]) as f32 * (1.0 / 16.0);
                let y = (y10 - y_off) * y_scale;
                let cb = (u10 - 512.0) * uv_scale;
                let cr = (v10 - 512.0) * uv_scale;
                let rgb = [
                    (y + rv * cr).clamp(0.0, 1.0),
                    (y + gu * cb + gv * cr).clamp(0.0, 1.0),
                    (y + bu * cb).clamp(0.0, 1.0),
                ];
                *pixel = tone_map_rgb(rgb, spec, &curve);
            }
        }
        Ok(bgra)
    }

    // unpacks 8-bit semi-planar nv12 tagged with pq/hlg transfer to sdr bgra
    #[cfg(not(target_os = "macos"))]
    #[cfg_attr(target_os = "windows", allow(dead_code))]
    #[allow(clippy::too_many_arguments)]
    pub(super) fn unpack_nv12_hdr(
        y_plane: &[u8],
        y_stride: usize,
        uv_plane: &[u8],
        uv_stride: usize,
        (width, height): (u32, u32),
        spec: HdrSpec,
    ) -> Result<Vec<u8>, String> {
        let (w, h) = (width as usize, height as usize);
        if w == 0 || h == 0 {
            return Err("empty nv12 hdr frame".to_string());
        }
        let (cw, ch) = (w.div_ceil(2), h.div_ceil(2));
        if y_stride < w || uv_stride < cw * 2 {
            return Err("nv12 hdr stride is narrower than the plane".to_string());
        }
        let y_needed = (h - 1) * y_stride + w;
        let uv_needed = (ch - 1) * uv_stride + cw * 2;
        if y_plane.len() < y_needed || uv_plane.len() < uv_needed {
            return Err("nv12 hdr buffer is truncated".to_string());
        }
        let (rv, gu, gv, bu) = yuv_matrix(spec.kr, spec.kb);
        let (y_off, y_scale, uv_scale) = if spec.studio {
            (16.0f32, 1.0 / 219.0f32, 1.0 / 224.0f32)
        } else {
            (0.0f32, 1.0 / 255.0f32, 1.0 / 255.0f32)
        };
        let curve = sdr_curve(spec.peak_nits);
        let mut bgra = vec![0u8; w * h * 4];
        let mut uv_row = vec![0u16; cw * 2];
        for row in 0..h {
            let cy0 = (row / 2).min(ch - 1);
            let cy1 = if row & 1 == 0 {
                cy0.saturating_sub(1)
            } else {
                (cy0 + 1).min(ch - 1)
            };
            let uv0 = &uv_plane[cy0 * uv_stride..cy0 * uv_stride + cw * 2];
            let uv1 = &uv_plane[cy1 * uv_stride..cy1 * uv_stride + cw * 2];
            for i in 0..cw * 2 {
                uv_row[i] = u16::from(uv0[i]) * 3 + u16::from(uv1[i]);
            }
            let y_line = &y_plane[row * y_stride..row * y_stride + w];
            let out = &mut bgra[row * w * 4..(row + 1) * w * 4];
            for (col, (&y_byte, pixel)) in y_line
                .iter()
                .zip(out.as_chunks_mut::<4>().0.iter_mut())
                .enumerate()
            {
                let cx0 = (col / 2).min(cw - 1);
                let cx1 = if col & 1 == 0 {
                    cx0.saturating_sub(1)
                } else {
                    (cx0 + 1).min(cw - 1)
                };
                let u8f =
                    (f32::from(uv_row[cx0 * 2]) * 3.0 + f32::from(uv_row[cx1 * 2])) * (1.0 / 16.0);
                let v8f = (f32::from(uv_row[cx0 * 2 + 1]) * 3.0 + f32::from(uv_row[cx1 * 2 + 1]))
                    * (1.0 / 16.0);
                let y = (f32::from(y_byte) - y_off) * y_scale;
                let cb = (u8f - 128.0) * uv_scale;
                let cr = (v8f - 128.0) * uv_scale;
                let rgb = [
                    (y + rv * cr).clamp(0.0, 1.0),
                    (y + gu * cb + gv * cr).clamp(0.0, 1.0),
                    (y + bu * cb).clamp(0.0, 1.0),
                ];
                *pixel = tone_map_rgb(rgb, spec, &curve);
            }
        }
        Ok(bgra)
    }

    #[cfg(not(target_os = "macos"))]
    #[cfg_attr(target_os = "windows", allow(dead_code))]
    pub(super) fn scale_bgra_bilinear(
        src: &[u8],
        (src_w, src_h): (u32, u32),
        (dst_w, dst_h): (u32, u32),
    ) -> Vec<u8> {
        let mut out = vec![0u8; dst_w as usize * dst_h as usize * 4];
        let sx_scale = src_w as f32 / dst_w as f32;
        let sy_scale = src_h as f32 / dst_h as f32;
        let max_x = (src_w - 1) as f32;
        let max_y = (src_h - 1) as f32;
        for y in 0..dst_h as usize {
            let fy = ((y as f32 + 0.5) * sy_scale - 0.5).clamp(0.0, max_y);
            let y0 = fy.floor() as usize;
            let y1 = (y0 + 1).min(src_h as usize - 1);
            let wy = fy - y0 as f32;
            let row0 = y0 * src_w as usize * 4;
            let row1 = y1 * src_w as usize * 4;
            let dst_row = &mut out[y * dst_w as usize * 4..(y + 1) * dst_w as usize * 4];
            for (x, px) in dst_row.as_chunks_mut::<4>().0.iter_mut().enumerate() {
                let fx = ((x as f32 + 0.5) * sx_scale - 0.5).clamp(0.0, max_x);
                let x0 = fx.floor() as usize;
                let x1 = (x0 + 1).min(src_w as usize - 1);
                let wx = fx - x0 as f32;
                let p00 = &src[row0 + x0 * 4..row0 + x0 * 4 + 4];
                let p10 = &src[row0 + x1 * 4..row0 + x1 * 4 + 4];
                let p01 = &src[row1 + x0 * 4..row1 + x0 * 4 + 4];
                let p11 = &src[row1 + x1 * 4..row1 + x1 * 4 + 4];
                for c in 0..3 {
                    let top = f32::from(p00[c]) * (1.0 - wx) + f32::from(p10[c]) * wx;
                    let bot = f32::from(p01[c]) * (1.0 - wx) + f32::from(p11[c]) * wx;
                    px[c] = (top * (1.0 - wy) + bot * wy).round().clamp(0.0, 255.0) as u8;
                }
                px[3] = 255;
            }
        }
        out
    }
}

#[cfg(target_os = "windows")]
mod platform {
    use super::annexb::{self, AvccConfig};
    use super::audio_config;
    use super::hdr::sdr_curve;
    use super::mp4::{edit_shift, fragmented_end, headers};
    use super::nv12::ycbcr_rows;
    pub(super) use super::nv12::{Area, CpuUnpack, natural_size, unpack_nv12};
    use super::yuv_encode;
    use super::{
        AudioChunk, AudioDecoderConfig, AudioEncoderConfig, AudioInfo, AudioPacketDecoder,
        AudioPacketEncoder, AudioReader, CodecCapabilityDetail, CodecCapabilityMatrix,
        DecodedAudioData, DecodedVideoFrame, EncodedAudioChunk, EncodedAudioPacket,
        EncodedChunkKind, EncodedVideoChunk, EncodedVideoPacket, HardwareAcceleration, MediaCodec,
        MediaInfo, MediaSource, VideoDecoderConfig, VideoEncodeOptions, VideoEncoderConfig,
        VideoFrame, VideoPacketDecoder, VideoPacketEncoder, VideoReader,
    };
    use ceri_engine::{MediaBytes, Nv12SurfaceInfo, RemoteBody, VideoColorSpace, VideoSurface};
    use std::ffi::c_void;
    use std::mem::ManuallyDrop;
    use std::os::windows::ffi::OsStrExt;
    use std::sync::atomic::AtomicU64;
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::sync::{Arc, Mutex, Once, OnceLock, PoisonError};
    use windows::Win32::Foundation::{CloseHandle, HANDLE, HMODULE, RECT};
    use windows::Win32::Foundation::{
        E_NOTIMPL, E_POINTER, S_FALSE, S_OK, STG_E_ACCESSDENIED, STG_E_INVALIDFUNCTION,
        STG_E_READFAULT,
    };
    use windows::Win32::Graphics::Direct3D::D3D11_SRV_DIMENSION_TEXTURE2D;
    use windows::Win32::Graphics::Direct3D::{
        D3D_DRIVER_TYPE, D3D_DRIVER_TYPE_HARDWARE, D3D_FEATURE_LEVEL,
        D3D_PRIMITIVE_TOPOLOGY_TRIANGLELIST, D3D_SHADER_MACRO, ID3DBlob,
    };
    use windows::Win32::Graphics::Direct3D11::{
        D3D11_BIND_CONSTANT_BUFFER, D3D11_BIND_RENDER_TARGET, D3D11_BIND_SHADER_RESOURCE,
        D3D11_BUFFER_DESC, D3D11_CPU_ACCESS_READ, D3D11_CREATE_DEVICE_BGRA_SUPPORT,
        D3D11_CREATE_DEVICE_FLAG, D3D11_CREATE_DEVICE_VIDEO_SUPPORT, D3D11_MAP_READ,
        D3D11_MAPPED_SUBRESOURCE, D3D11_RESOURCE_MISC_SHARED_KEYEDMUTEX,
        D3D11_RESOURCE_MISC_SHARED_NTHANDLE, D3D11_SDK_VERSION, D3D11_SUBRESOURCE_DATA,
        D3D11_TEX2D_VPIV, D3D11_TEX2D_VPOV, D3D11_TEXTURE2D_DESC, D3D11_USAGE, D3D11_USAGE_DEFAULT,
        D3D11_USAGE_IMMUTABLE, D3D11_USAGE_STAGING, D3D11_VIDEO_FRAME_FORMAT_PROGRESSIVE,
        D3D11_VIDEO_PROCESSOR_CONTENT_DESC, D3D11_VIDEO_PROCESSOR_INPUT_VIEW_DESC,
        D3D11_VIDEO_PROCESSOR_INPUT_VIEW_DESC_0, D3D11_VIDEO_PROCESSOR_OUTPUT_VIEW_DESC,
        D3D11_VIDEO_PROCESSOR_OUTPUT_VIEW_DESC_0, D3D11_VIDEO_PROCESSOR_STREAM,
        D3D11_VIDEO_USAGE_PLAYBACK_NORMAL, D3D11_VIEWPORT, D3D11_VPIV_DIMENSION_TEXTURE2D,
        D3D11_VPOV_DIMENSION_TEXTURE2D, ID3D11Buffer, ID3D11Device, ID3D11DeviceContext,
        ID3D11Multithread, ID3D11PixelShader, ID3D11Texture2D, ID3D11VertexShader,
        ID3D11VideoContext1, ID3D11VideoDevice, ID3D11VideoProcessor,
        ID3D11VideoProcessorEnumerator, ID3D11VideoProcessorEnumerator1,
        ID3D11VideoProcessorOutputView,
    };
    use windows::Win32::Graphics::Direct3D11::{
        D3D11_BIND_SHADER_RESOURCE as SHADER_READ, D3D11_COMPARISON_NEVER,
        D3D11_FILTER_MIN_MAG_LINEAR_MIP_POINT, D3D11_SAMPLER_DESC, D3D11_SHADER_RESOURCE_VIEW_DESC,
        D3D11_SHADER_RESOURCE_VIEW_DESC_0, D3D11_TEX2D_SRV, D3D11_TEXTURE_ADDRESS_CLAMP,
        ID3D11SamplerState,
    };
    use windows::Win32::Graphics::Dxgi::Common::{
        DXGI_COLOR_SPACE_RGB_FULL_G22_NONE_P709, DXGI_COLOR_SPACE_RGB_FULL_G2084_NONE_P2020,
        DXGI_COLOR_SPACE_TYPE, DXGI_COLOR_SPACE_YCBCR_FULL_G22_LEFT_P601,
        DXGI_COLOR_SPACE_YCBCR_FULL_G22_LEFT_P709, DXGI_COLOR_SPACE_YCBCR_FULL_G22_LEFT_P2020,
        DXGI_COLOR_SPACE_YCBCR_STUDIO_G22_LEFT_P601, DXGI_COLOR_SPACE_YCBCR_STUDIO_G22_LEFT_P709,
        DXGI_COLOR_SPACE_YCBCR_STUDIO_G22_LEFT_P2020,
        DXGI_COLOR_SPACE_YCBCR_STUDIO_G2084_LEFT_P2020,
        DXGI_COLOR_SPACE_YCBCR_STUDIO_GHLG_TOPLEFT_P2020, DXGI_FORMAT, DXGI_FORMAT_B8G8R8A8_UNORM,
        DXGI_FORMAT_NV12, DXGI_FORMAT_P010, DXGI_FORMAT_R10G10B10A2_UNORM, DXGI_SAMPLE_DESC,
    };
    use windows::Win32::Graphics::Dxgi::Common::{DXGI_FORMAT_R8_UNORM, DXGI_FORMAT_R8G8_UNORM};
    use windows::Win32::Graphics::Dxgi::{
        DXGI_SHARED_RESOURCE_READ, DXGI_SHARED_RESOURCE_WRITE, IDXGIKeyedMutex, IDXGIResource1,
    };
    use windows::Win32::Media::MediaFoundation::{
        CODECAPI_AVEncCommonMeanBitRate, CODECAPI_AVEncMPVDefaultBPictureCount,
        CODECAPI_AVEncVideoForceKeyFrame, ICodecAPI, IMF2DBuffer, IMFActivate, IMFAttributes,
        IMFByteStream, IMFDXGIBuffer, IMFDXGIDeviceManager, IMFMediaBuffer, IMFMediaType,
        IMFSample, IMFSourceReader, IMFTransform, MF_BYTESTREAM_CONTENT_TYPE, MF_E_NOTACCEPTING,
        MF_E_TRANSFORM_NEED_MORE_INPUT, MF_E_TRANSFORM_STREAM_CHANGE,
        MF_MT_AAC_AUDIO_PROFILE_LEVEL_INDICATION, MF_MT_AAC_PAYLOAD_TYPE,
        MF_MT_AUDIO_AVG_BYTES_PER_SECOND, MF_MT_AUDIO_BITS_PER_SAMPLE, MF_MT_AUDIO_BLOCK_ALIGNMENT,
        MF_MT_AUDIO_NUM_CHANNELS, MF_MT_AUDIO_SAMPLES_PER_SECOND, MF_MT_AVG_BITRATE,
        MF_MT_DEFAULT_STRIDE, MF_MT_FRAME_RATE, MF_MT_FRAME_SIZE, MF_MT_INTERLACE_MODE,
        MF_MT_MAJOR_TYPE, MF_MT_MAX_LUMINANCE_LEVEL, MF_MT_MAX_MASTERING_LUMINANCE,
        MF_MT_MINIMUM_DISPLAY_APERTURE, MF_MT_MPEG2_PROFILE, MF_MT_PIXEL_ASPECT_RATIO,
        MF_MT_SUBTYPE, MF_MT_TRANSFER_FUNCTION, MF_MT_USER_DATA, MF_MT_VIDEO_NOMINAL_RANGE,
        MF_MT_YUV_MATRIX, MF_PD_DURATION, MF_READWRITE_ENABLE_HARDWARE_TRANSFORMS,
        MF_SA_D3D11_AWARE, MF_SOURCE_READER_ALL_STREAMS, MF_SOURCE_READER_D3D_MANAGER,
        MF_SOURCE_READER_ENABLE_VIDEO_PROCESSING, MF_SOURCE_READER_FIRST_AUDIO_STREAM,
        MF_SOURCE_READER_FIRST_VIDEO_STREAM, MF_SOURCE_READER_MEDIASOURCE,
        MF_SOURCE_READERF_CURRENTMEDIATYPECHANGED, MF_SOURCE_READERF_ENDOFSTREAM,
        MF_SOURCE_READERF_ERROR, MF_VERSION, MFAudioFormat_AAC, MFAudioFormat_Float,
        MFAudioFormat_Opus, MFAudioFormat_PCM, MFAudioFormat_Vorbis, MFMediaType_Audio,
        MFMediaType_Video, MFNominalRange_0_255, MFSTARTUP_LITE, MFSampleExtension_CleanPoint,
        MFT_CATEGORY_AUDIO_DECODER, MFT_CATEGORY_AUDIO_ENCODER, MFT_CATEGORY_VIDEO_DECODER,
        MFT_CATEGORY_VIDEO_ENCODER, MFT_ENUM_FLAG_ASYNCMFT, MFT_ENUM_FLAG_HARDWARE,
        MFT_ENUM_FLAG_LOCALMFT, MFT_ENUM_FLAG_SORTANDFILTER, MFT_ENUM_FLAG_SYNCMFT,
        MFT_MESSAGE_COMMAND_DRAIN, MFT_MESSAGE_COMMAND_FLUSH, MFT_MESSAGE_NOTIFY_BEGIN_STREAMING,
        MFT_MESSAGE_NOTIFY_START_OF_STREAM, MFT_MESSAGE_SET_D3D_MANAGER, MFT_OUTPUT_DATA_BUFFER,
        MFT_OUTPUT_STREAM_CAN_PROVIDE_SAMPLES, MFT_OUTPUT_STREAM_PROVIDES_SAMPLES,
        MFT_REGISTER_TYPE_INFO, MFVideoArea, MFVideoFormat_AV1, MFVideoFormat_H264,
        MFVideoFormat_HEVC, MFVideoFormat_NV12, MFVideoFormat_P010, MFVideoFormat_RGB32,
        MFVideoFormat_VP80, MFVideoFormat_VP90, MFVideoInterlace_Progressive,
        MFVideoTransFunc_2084, MFVideoTransFunc_HLG, MFVideoTransferFunction,
        MFVideoTransferMatrix, MFVideoTransferMatrix_BT601, MFVideoTransferMatrix_BT709,
        MFVideoTransferMatrix_BT2020_10, MFVideoTransferMatrix_BT2020_12, eAVEncH264VProfile,
        eAVEncH264VProfile_Base, eAVEncH264VProfile_High, eAVEncH264VProfile_Main,
    };
    use windows::Win32::System::Com::StructuredStorage::PROPVARIANT;
    use windows::Win32::System::Com::{
        COINIT_MULTITHREADED, CoInitializeEx, CoTaskMemFree, CoUninitialize,
    };
    use windows::Win32::System::Com::{
        ISequentialStream_Impl, IStream, IStream_Impl, LOCKTYPE, STATFLAG, STATSTG, STGC,
        STGM_READ, STGTY_STREAM, STREAM_SEEK, STREAM_SEEK_CUR, STREAM_SEEK_END, STREAM_SEEK_SET,
    };
    use windows::Win32::System::LibraryLoader::{GetProcAddress, LoadLibraryW};
    use windows::Win32::System::Threading::INFINITE;
    use windows::Win32::System::Variant::{
        VARIANT, VARIANT_0, VARIANT_0_0, VARIANT_0_0_0, VT_I8, VT_UI4, VT_UI8,
    };
    use windows::core::{GUID, Interface, PCSTR, PCWSTR, s, w};
    use windows::core::{HRESULT, implement};

    type FarProc = unsafe extern "system" fn() -> isize;
    type CreateDeviceFn = unsafe extern "system" fn(
        *mut c_void,
        D3D_DRIVER_TYPE,
        HMODULE,
        D3D11_CREATE_DEVICE_FLAG,
        *const D3D_FEATURE_LEVEL,
        u32,
        u32,
        *mut *mut c_void,
        *mut D3D_FEATURE_LEVEL,
        *mut *mut c_void,
    ) -> HRESULT;
    type CompileFn = unsafe extern "system" fn(
        *const c_void,
        usize,
        PCSTR,
        *const D3D_SHADER_MACRO,
        *mut c_void,
        PCSTR,
        PCSTR,
        u32,
        u32,
        *mut *mut c_void,
        *mut *mut c_void,
    ) -> HRESULT;
    type MfStartupFn = unsafe extern "system" fn(u32, u32) -> HRESULT;
    type MfCreateAttributesFn = unsafe extern "system" fn(*mut *mut c_void, u32) -> HRESULT;
    type MfCreateMediaTypeFn = unsafe extern "system" fn(*mut *mut c_void) -> HRESULT;
    type MfCreateDxgiManagerFn = unsafe extern "system" fn(*mut u32, *mut *mut c_void) -> HRESULT;
    type MfCreateByteStreamFn = unsafe extern "system" fn(*mut c_void, *mut *mut c_void) -> HRESULT;
    type MfCreateSampleFn = unsafe extern "system" fn(*mut *mut c_void) -> HRESULT;
    type MfCreateMemoryBufferFn = unsafe extern "system" fn(u32, *mut *mut c_void) -> HRESULT;
    type MftEnumExFn = unsafe extern "system" fn(
        GUID,
        u32,
        *const MFT_REGISTER_TYPE_INFO,
        *const MFT_REGISTER_TYPE_INFO,
        *mut *mut *mut c_void,
        *mut u32,
    ) -> HRESULT;
    type MfCreateReaderFromUrlFn =
        unsafe extern "system" fn(PCWSTR, *mut c_void, *mut *mut c_void) -> HRESULT;
    type MfCreateReaderFromStreamFn =
        unsafe extern "system" fn(*mut c_void, *mut c_void, *mut *mut c_void) -> HRESULT;

    struct MfPlat {
        startup: MfStartupFn,
        create_attributes: MfCreateAttributesFn,
        create_media_type: MfCreateMediaTypeFn,
        create_dxgi_manager: MfCreateDxgiManagerFn,
        create_byte_stream: MfCreateByteStreamFn,
        create_sample: Option<MfCreateSampleFn>,
        create_memory_buffer: Option<MfCreateMemoryBufferFn>,
        enum_mfts: Option<MftEnumExFn>,
    }

    struct MfReadWrite {
        from_url: MfCreateReaderFromUrlFn,
        from_byte_stream: MfCreateReaderFromStreamFn,
    }

    fn d3d11_create_device() -> Option<CreateDeviceFn> {
        static FN: OnceLock<Option<CreateDeviceFn>> = OnceLock::new();
        *FN.get_or_init(|| {
            // safety: d3d11 stays loaded for the process lifetime and export matches sdk abi
            unsafe {
                let module = LoadLibraryW(w!("d3d11.dll")).ok()?;
                let proc = GetProcAddress(module, s!("D3D11CreateDevice"))?;
                Some(std::mem::transmute::<FarProc, CreateDeviceFn>(proc))
            }
        })
    }

    fn d3d_compile() -> Result<CompileFn, String> {
        static FN: OnceLock<Result<CompileFn, String>> = OnceLock::new();
        FN.get_or_init(|| {
            // safety: d3dcompiler_47 stays loaded for the process lifetime and export matches sdk abi
            unsafe {
                let module = LoadLibraryW(w!("d3dcompiler_47.dll")).map_err(text)?;
                let proc = GetProcAddress(module, s!("D3DCompile"))
                    .ok_or_else(|| "D3DCompile was not found".to_string())?;
                Ok(std::mem::transmute::<FarProc, CompileFn>(proc))
            }
        })
        .as_ref()
        .copied()
        .map_err(Clone::clone)
    }

    fn mfplat() -> Result<&'static MfPlat, String> {
        static API: OnceLock<Result<MfPlat, String>> = OnceLock::new();
        API.get_or_init(|| {
            // safety: mfplat stays loaded for the process lifetime and exports match media foundation abi
            unsafe {
                let module = LoadLibraryW(w!("mfplat.dll")).map_err(text)?;
                Ok(MfPlat {
                    startup: std::mem::transmute::<FarProc, MfStartupFn>(
                        GetProcAddress(module, s!("MFStartup"))
                            .ok_or_else(|| "MFStartup was not found".to_string())?,
                    ),
                    create_attributes: std::mem::transmute::<FarProc, MfCreateAttributesFn>(
                        GetProcAddress(module, s!("MFCreateAttributes"))
                            .ok_or_else(|| "MFCreateAttributes was not found".to_string())?,
                    ),
                    create_media_type: std::mem::transmute::<FarProc, MfCreateMediaTypeFn>(
                        GetProcAddress(module, s!("MFCreateMediaType"))
                            .ok_or_else(|| "MFCreateMediaType was not found".to_string())?,
                    ),
                    create_dxgi_manager: std::mem::transmute::<FarProc, MfCreateDxgiManagerFn>(
                        GetProcAddress(module, s!("MFCreateDXGIDeviceManager"))
                            .ok_or_else(|| "MFCreateDXGIDeviceManager was not found".to_string())?,
                    ),
                    create_byte_stream: std::mem::transmute::<FarProc, MfCreateByteStreamFn>(
                        GetProcAddress(module, s!("MFCreateMFByteStreamOnStream")).ok_or_else(
                            || "MFCreateMFByteStreamOnStream was not found".to_string(),
                        )?,
                    ),
                    create_sample: GetProcAddress(module, s!("MFCreateSample"))
                        .map(|proc| std::mem::transmute::<FarProc, MfCreateSampleFn>(proc)),
                    create_memory_buffer: GetProcAddress(module, s!("MFCreateMemoryBuffer"))
                        .map(|proc| std::mem::transmute::<FarProc, MfCreateMemoryBufferFn>(proc)),
                    enum_mfts: GetProcAddress(module, s!("MFTEnumEx"))
                        .map(|proc| std::mem::transmute::<FarProc, MftEnumExFn>(proc)),
                })
            }
        })
        .as_ref()
        .map_err(Clone::clone)
    }

    fn mfreadwrite() -> Result<&'static MfReadWrite, String> {
        static API: OnceLock<Result<MfReadWrite, String>> = OnceLock::new();
        API.get_or_init(|| {
            // safety: mfreadwrite stays loaded for the process lifetime and exports match media foundation abi
            unsafe {
                let module = LoadLibraryW(w!("mfreadwrite.dll")).map_err(text)?;
                Ok(MfReadWrite {
                    from_url: std::mem::transmute::<FarProc, MfCreateReaderFromUrlFn>(
                        GetProcAddress(module, s!("MFCreateSourceReaderFromURL")).ok_or_else(
                            || "MFCreateSourceReaderFromURL was not found".to_string(),
                        )?,
                    ),
                    from_byte_stream: std::mem::transmute::<FarProc, MfCreateReaderFromStreamFn>(
                        GetProcAddress(module, s!("MFCreateSourceReaderFromByteStream"))
                            .ok_or_else(|| {
                                "MFCreateSourceReaderFromByteStream was not found".to_string()
                            })?,
                    ),
                })
            }
        })
        .as_ref()
        .map_err(Clone::clone)
    }

    pub(super) const TYPES: &[&str] = &[
        "video/mp4",
        "video/webm",
        "video/x-matroska",
        "audio/mp4",
        "audio/x-m4a",
        "audio/mpeg",
        "audio/mp3",
        "audio/x-mp3",
        "audio/aac",
        "audio/webm",
        "audio/ogg",
        "application/ogg",
    ];

    fn decoder_available(codec: MediaCodec, hardware: bool) -> bool {
        static SOFTWARE: [OnceLock<bool>; 8] = [const { OnceLock::new() }; 8];
        static HARDWARE: [OnceLock<bool>; 8] = [const { OnceLock::new() }; 8];
        let cached = if hardware { &HARDWARE } else { &SOFTWARE };
        *cached[codec as usize].get_or_init(|| {
            let Ok(_apartment) = apartment() else {
                return false;
            };
            let Some(enum_mfts) = mfplat().ok().and_then(|mf| mf.enum_mfts) else {
                return false;
            };
            let (category, major) = if codec.is_audio() {
                (MFT_CATEGORY_AUDIO_DECODER, MFMediaType_Audio)
            } else {
                (MFT_CATEGORY_VIDEO_DECODER, MFMediaType_Video)
            };
            let subtype = match codec {
                MediaCodec::H264 => MFVideoFormat_H264,
                MediaCodec::Hevc => MFVideoFormat_HEVC,
                MediaCodec::Vp8 => MFVideoFormat_VP80,
                MediaCodec::Vp9 => MFVideoFormat_VP90,
                MediaCodec::Av1 => MFVideoFormat_AV1,
                MediaCodec::Vorbis => MFAudioFormat_Vorbis,
                MediaCodec::Opus => MFAudioFormat_Opus,
                MediaCodec::Aac => MFAudioFormat_AAC,
            };
            let kinds = if hardware {
                MFT_ENUM_FLAG_HARDWARE.0
            } else {
                MFT_ENUM_FLAG_SYNCMFT.0 | MFT_ENUM_FLAG_ASYNCMFT.0 | MFT_ENUM_FLAG_LOCALMFT.0
            };
            let flags = (kinds | MFT_ENUM_FLAG_SORTANDFILTER.0) as u32;
            let input = MFT_REGISTER_TYPE_INFO {
                guidMajorType: major,
                guidSubtype: subtype,
            };
            let mut activates: *mut *mut c_void = std::ptr::null_mut();
            let mut count = 0u32;
            // safety: input and out pointers are valid locals; returned com array is released below
            let hr = unsafe {
                enum_mfts(
                    category,
                    flags,
                    &input,
                    std::ptr::null(),
                    &mut activates,
                    &mut count,
                )
            };
            if !activates.is_null() {
                // safety: mftenumex allocated an array of count imfactivate pointers via cotaskmemalloc
                unsafe {
                    for idx in 0..count as usize {
                        let raw = *activates.add(idx);
                        if !raw.is_null() {
                            drop(IMFActivate::from_raw(raw));
                        }
                    }
                    CoTaskMemFree(Some(activates.cast()));
                }
            }
            hr.is_ok() && count > 0
        })
    }

    pub(super) fn supports(codec: MediaCodec) -> bool {
        decoder_available(codec, false) || decoder_available(codec, true)
    }

    pub(super) fn codec_capability_matrix() -> CodecCapabilityMatrix {
        static MATRIX: OnceLock<CodecCapabilityMatrix> = OnceLock::new();
        *MATRIX.get_or_init(|| {
            let detail = |codec| CodecCapabilityDetail {
                software: decoder_available(codec, false),
                hardware: decoder_available(codec, true),
            };
            CodecCapabilityMatrix {
                h264: detail(MediaCodec::H264),
                hevc: detail(MediaCodec::Hevc),
                vp8: detail(MediaCodec::Vp8),
                vorbis: detail(MediaCodec::Vorbis),
                vp9: detail(MediaCodec::Vp9),
                av1: detail(MediaCodec::Av1),
                opus: detail(MediaCodec::Opus),
                aac: detail(MediaCodec::Aac),
            }
        })
    }

    pub(super) struct MfPacketDecoder {
        transform: IMFTransform,
        mf: &'static MfPlat,
        avcc: Option<AvccConfig>,
        coded: (u32, u32),
        stride: i32,
        picture: Area,
        cpu_unpack: Option<CpuUnpack>,
        // set while the decoder works on the gpu, whose frames stay there
        gpu: Option<&'static Gpu>,
        converter: Option<Converter>,
        provides_samples: bool,
        min_output_bytes: u32,
        // declared last so the com transform drops before co-uninitialize
        _apartment: Apartment,
    }

    // safety: video decoder queue creates, calls, and drops mf packet decoder on one worker thread
    unsafe impl Send for MfPacketDecoder {}

    pub(super) fn open_video_decoder(
        config: &VideoDecoderConfig,
    ) -> Result<Box<dyn VideoPacketDecoder>, String> {
        Ok(Box::new(packet_decoder(config, None)?))
    }

    pub(super) fn open_playback_decoder(
        config: &VideoDecoderConfig,
    ) -> Result<Box<dyn VideoPacketDecoder>, String> {
        let on_gpu = gpu().and_then(|gpu| packet_decoder(config, Some(gpu)).ok());
        match on_gpu {
            Some(decoder) => Ok(Box::new(decoder)),
            None => open_video_decoder(config),
        }
    }

    fn packet_decoder(
        config: &VideoDecoderConfig,
        gpu: Option<&'static Gpu>,
    ) -> Result<MfPacketDecoder, String> {
        let codec = MediaCodec::from_rfc6381(&config.codec)
            .filter(|codec| codec.is_video())
            .ok_or_else(|| format!("unsupported video codec: {}", config.codec))?;
        let subtype = match codec {
            MediaCodec::H264 => MFVideoFormat_H264,
            MediaCodec::Hevc => MFVideoFormat_HEVC,
            MediaCodec::Vp8 => MFVideoFormat_VP80,
            MediaCodec::Vp9 => MFVideoFormat_VP90,
            MediaCodec::Av1 => MFVideoFormat_AV1,
            _ => unreachable!(),
        };
        let avcc = if codec == MediaCodec::H264 {
            match config.description.as_deref() {
                Some(desc) if !desc.is_empty() && !annexb::has_start_code(desc) => {
                    Some(annexb::parse_avcc(desc)?)
                }
                _ => None,
            }
        } else {
            None
        };
        let _apartment = apartment()?;
        let mf = mfplat()?;
        let enum_mfts = mf
            .enum_mfts
            .ok_or_else(|| "MFTEnumEx was not found".to_string())?;
        if mf.create_sample.is_none() || mf.create_memory_buffer.is_none() {
            return Err("MFCreateSample or MFCreateMemoryBuffer was not found".to_string());
        }
        let input_info = MFT_REGISTER_TYPE_INFO {
            guidMajorType: MFMediaType_Video,
            guidSubtype: subtype,
        };
        let flags = (MFT_ENUM_FLAG_SYNCMFT.0
            | MFT_ENUM_FLAG_LOCALMFT.0
            | MFT_ENUM_FLAG_SORTANDFILTER.0) as u32;
        let mut activates: *mut *mut c_void = std::ptr::null_mut();
        let mut count = 0u32;
        // safety: input_info and out pointers are valid locals; all returned activates are released below
        let hr = unsafe {
            enum_mfts(
                MFT_CATEGORY_VIDEO_DECODER,
                flags,
                &input_info,
                std::ptr::null(),
                &mut activates,
                &mut count,
            )
        };
        let mut transform: Option<IMFTransform> = None;
        if !activates.is_null() {
            // safety: mftenumex allocated count imfactivate pointers via cotaskmemalloc
            unsafe {
                for idx in 0..count as usize {
                    let raw = *activates.add(idx);
                    if !raw.is_null() {
                        let activate = IMFActivate::from_raw(raw);
                        if transform.is_none()
                            && let Ok(found) = activate.ActivateObject::<IMFTransform>()
                        {
                            transform = Some(found);
                        }
                    }
                }
                CoTaskMemFree(Some(activates.cast()));
            }
        }
        hr.ok().map_err(text)?;
        let transform =
            transform.ok_or_else(|| format!("no media foundation decoder mft for {codec:?}"))?;

        // safety: transform is newly activated on the current mta thread
        unsafe {
            if let Some(gpu) = gpu {
                let aware = transform
                    .GetAttributes()
                    .and_then(|attributes| attributes.GetUINT32(&MF_SA_D3D11_AWARE));
                if aware != Ok(1) {
                    return Err(format!("the {codec:?} decoder works without direct3d 11"));
                }
                transform
                    .ProcessMessage(MFT_MESSAGE_SET_D3D_MANAGER, gpu.manager.as_raw() as usize)
                    .map_err(text)?;
            }
            let mut raw_input: *mut c_void = std::ptr::null_mut();
            (mf.create_media_type)(&mut raw_input).ok().map_err(text)?;
            let input_type = (!raw_input.is_null())
                .then(|| IMFMediaType::from_raw(raw_input))
                .ok_or("media foundation gave no input media type")?;
            input_type
                .SetGUID(&MF_MT_MAJOR_TYPE, &MFMediaType_Video)
                .map_err(text)?;
            input_type.SetGUID(&MF_MT_SUBTYPE, &subtype).map_err(text)?;
            if let (Some(w), Some(h)) = (config.coded_width, config.coded_height) {
                let packed = (u64::from(w) << 32) | u64::from(h);
                let _ = input_type.SetUINT64(&MF_MT_FRAME_SIZE, packed);
            }
            transform.SetInputType(0, &input_type, 0).map_err(text)?;
        }

        let mut decoder = MfPacketDecoder {
            transform,
            mf,
            avcc,
            coded: (0, 0),
            stride: 0,
            picture: Area {
                left: 0,
                top: 0,
                width: 0,
                height: 0,
            },
            cpu_unpack: None,
            gpu,
            converter: None,
            provides_samples: false,
            min_output_bytes: 0,
            _apartment,
        };
        decoder.select_output_type()?;
        // safety: notifies the mft that streaming is starting on this thread
        unsafe {
            let _ = decoder
                .transform
                .ProcessMessage(MFT_MESSAGE_NOTIFY_BEGIN_STREAMING, 0);
            let _ = decoder
                .transform
                .ProcessMessage(MFT_MESSAGE_NOTIFY_START_OF_STREAM, 0);
        }
        Ok(decoder)
    }

    impl MfPacketDecoder {
        fn select_output_type(&mut self) -> Result<(), String> {
            // safety: queries available output media types on stream 0 of the active mft
            unsafe {
                let mut rgb_candidate = None;
                let mut nv12_candidate = None;
                let mut deep_candidate = None;
                for index in 0..64u32 {
                    let Ok(candidate) = self.transform.GetOutputAvailableType(0, index) else {
                        break;
                    };
                    let Ok(subtype) = candidate.GetGUID(&MF_MT_SUBTYPE) else {
                        continue;
                    };
                    if subtype == MFVideoFormat_NV12 && nv12_candidate.is_none() {
                        nv12_candidate = Some(candidate);
                        break;
                    }
                    if subtype == MFVideoFormat_RGB32 && rgb_candidate.is_none() {
                        rgb_candidate = Some(candidate);
                    } else if subtype == MFVideoFormat_P010 && self.gpu.is_some() {
                        deep_candidate = Some(candidate);
                    }
                }
                let chosen = nv12_candidate
                    .or(deep_candidate)
                    .or(rgb_candidate)
                    .ok_or("media foundation decoder exposed neither nv12 nor rgb32 output")?;
                self.transform.SetOutputType(0, &chosen, 0).map_err(text)?;
                let current = self.transform.GetOutputCurrentType(0).unwrap_or(chosen);
                self.update_output_format(&current)?;
                let stream_info = self.transform.GetOutputStreamInfo(0).map_err(text)?;
                let provides = (MFT_OUTPUT_STREAM_PROVIDES_SAMPLES.0
                    | MFT_OUTPUT_STREAM_CAN_PROVIDE_SAMPLES.0)
                    as u32;
                self.provides_samples = (stream_info.dwFlags & provides) != 0;
                self.min_output_bytes = stream_info.cbSize;
            }
            Ok(())
        }

        fn update_output_format(&mut self, current: &IMFMediaType) -> Result<(), String> {
            // safety: reads standard video attributes from the active output media type
            unsafe {
                (self.picture, self.coded) = picture(current)?;
                let subtype = current.GetGUID(&MF_MT_SUBTYPE).ok();
                let is_nv12 = subtype == Some(MFVideoFormat_NV12);
                let default_stride = if is_nv12 {
                    self.coded.0 as i32
                } else {
                    self.coded.0 as i32 * 4
                };
                self.stride = current
                    .GetUINT32(&MF_MT_DEFAULT_STRIDE)
                    .map_or(default_stride, |stride| stride as i32);
                if is_nv12 {
                    let space = color_space(current, None, self.picture.height);
                    self.cpu_unpack =
                        unpacking_rows(space, self.picture, self.coded).map(CpuUnpack::from_rows);
                } else {
                    self.cpu_unpack = None;
                }
                self.converter = match self.gpu {
                    Some(gpu) if self.picture.width > 0 && self.picture.height > 0 => Some(
                        Converter::new(gpu, current, None, self.picture, self.coded)?,
                    ),
                    _ => None,
                };
            }
            Ok(())
        }

        fn make_sample(&self, capacity: u32) -> Result<(IMFSample, IMFMediaBuffer), String> {
            let create_sample = self
                .mf
                .create_sample
                .ok_or_else(|| "MFCreateSample unavailable".to_string())?;
            let create_buffer = self
                .mf
                .create_memory_buffer
                .ok_or_else(|| "MFCreateMemoryBuffer unavailable".to_string())?;
            // safety: creates a fresh com sample and contiguous memory buffer via mfplat
            unsafe {
                let mut raw_sample: *mut c_void = std::ptr::null_mut();
                create_sample(&mut raw_sample).ok().map_err(text)?;
                let sample = (!raw_sample.is_null())
                    .then(|| IMFSample::from_raw(raw_sample))
                    .ok_or("MFCreateSample returned null")?;
                let mut raw_buffer: *mut c_void = std::ptr::null_mut();
                create_buffer(capacity, &mut raw_buffer)
                    .ok()
                    .map_err(text)?;
                let buffer = (!raw_buffer.is_null())
                    .then(|| IMFMediaBuffer::from_raw(raw_buffer))
                    .ok_or("MFCreateMemoryBuffer returned null")?;
                sample.AddBuffer(&buffer).map_err(text)?;
                Ok((sample, buffer))
            }
        }

        // a decoder told of the gpu still answers in system memory for a stream the gpu cannot
        // decode
        fn frame_on_gpu(&mut self, sample: &IMFSample) -> Result<Option<Arc<Picture>>, String> {
            let (Some(gpu), Some(converter)) = (self.gpu, self.converter.as_mut()) else {
                return Ok(None);
            };
            // safety: the sample is held by the caller, and the converter takes its surface only
            // where it has one
            unsafe {
                let on_gpu = sample
                    .GetBufferByIndex(0)
                    .is_ok_and(|buffer| buffer.cast::<IMFDXGIBuffer>().is_ok());
                on_gpu.then(|| converter.convert(gpu, sample)).transpose()
            }
        }

        fn copy_sample_bgra(&self, buffer: &IMFMediaBuffer) -> Result<Vec<u8>, String> {
            if let Some(matrix) = self.cpu_unpack {
                let coded_h = self.coded.1 as usize;
                let uv_rows = coded_h / 2;
                // safety: locks the output buffer only while copying into owned bgra pixels
                unsafe {
                    if let Ok(planar) = buffer.cast::<IMF2DBuffer>() {
                        let mut first = std::ptr::null_mut();
                        let mut pitch = 0;
                        planar.Lock2D(&mut first, &mut pitch).map_err(text)?;
                        let unpacked = if pitch > 0 && pitch as usize >= self.coded.0 as usize {
                            let pitch = pitch as usize;
                            let y_len = pitch * coded_h;
                            let uv_len = pitch * uv_rows;
                            let y_plane = std::slice::from_raw_parts(first, y_len);
                            let uv_plane = std::slice::from_raw_parts(first.add(y_len), uv_len);
                            unpack_nv12(y_plane, uv_plane, pitch, self.coded, self.picture, matrix)
                        } else {
                            Err("mft gave a frame narrower than its picture".to_string())
                        };
                        planar.Unlock2D().map_err(text)?;
                        return unpacked;
                    }
                    let mut start = std::ptr::null_mut();
                    let mut length = 0;
                    buffer
                        .Lock(&mut start, None, Some(&mut length))
                        .map_err(text)?;
                    let pitch = self.stride.unsigned_abs() as usize;
                    let y_len = pitch * coded_h;
                    let uv_len = pitch * uv_rows;
                    let unpacked = if self.stride > 0
                        && pitch >= self.coded.0 as usize
                        && length as usize >= y_len + uv_len
                    {
                        let bytes = std::slice::from_raw_parts(start, length as usize);
                        unpack_nv12(
                            &bytes[..y_len],
                            &bytes[y_len..y_len + uv_len],
                            pitch,
                            self.coded,
                            self.picture,
                            matrix,
                        )
                    } else {
                        Err("mft gave a frame narrower than its picture".to_string())
                    };
                    buffer.Unlock().map_err(text)?;
                    return unpacked;
                }
            }
            let Area {
                left,
                top,
                width,
                height,
            } = self.picture;
            let row = width as usize * 4;
            let (skip, rows) = (left as usize * 4, height as usize);
            let coded = (self.coded.0 as usize * 4, self.coded.1 as usize);
            let mut bgra = Vec::with_capacity(row * rows);
            // safety: locks buffer for read and copies bounded rows within pitch and buffer length
            unsafe {
                let mut start = std::ptr::null_mut();
                let mut length = 0;
                buffer
                    .Lock(&mut start, None, Some(&mut length))
                    .map_err(text)?;
                let pitch = self.stride.unsigned_abs() as usize;
                if pitch >= coded.0 && length as usize >= pitch * coded.1 {
                    let bytes = std::slice::from_raw_parts(start, length as usize);
                    for y in top as usize..top as usize + rows {
                        let line = if self.stride < 0 { coded.1 - 1 - y } else { y };
                        bgra.extend_from_slice(&bytes[line * pitch + skip..][..row]);
                    }
                }
                buffer.Unlock().map_err(text)?;
            }
            if bgra.is_empty() {
                return Err("mft gave an empty rgb32 frame".to_string());
            }
            for pixel in bgra.as_chunks_mut::<4>().0 {
                pixel[3] = 255;
            }
            Ok(bgra)
        }

        fn drain_output(
            &mut self,
            fallback_ts: i64,
            fallback_duration: Option<u64>,
            out: &mut Vec<DecodedVideoFrame>,
        ) -> Result<(), String> {
            const MAX_DRAIN_ITERS: usize = 256;
            for _ in 0..MAX_DRAIN_ITERS {
                let allocated = if self.provides_samples {
                    None
                } else {
                    let est = self.coded.0.saturating_mul(self.coded.1).saturating_mul(4);
                    let cap = self.min_output_bytes.max(est).max(4096);
                    Some(self.make_sample(cap)?.0)
                };
                let mut output_buf = [MFT_OUTPUT_DATA_BUFFER {
                    dwStreamID: 0,
                    pSample: ManuallyDrop::new(allocated),
                    dwStatus: 0,
                    pEvents: ManuallyDrop::new(None),
                }];
                let mut status = 0u32;
                // safety: output_buf points to a live stack array and both manuallydrop fields are taken below
                let result = unsafe {
                    self.transform
                        .ProcessOutput(0, &mut output_buf, &mut status)
                };
                let [buf] = output_buf;
                let sample = ManuallyDrop::into_inner(buf.pSample);
                let _events = ManuallyDrop::into_inner(buf.pEvents);
                match result {
                    Ok(()) => {
                        if let Some(sample) = sample {
                            // safety: reads the times of a sample owned locally
                            let (ts_us, dur_us) = unsafe {
                                let ts = sample
                                    .GetSampleTime()
                                    .map(|ticks| ticks / 10)
                                    .unwrap_or(fallback_ts);
                                let dur = sample
                                    .GetSampleDuration()
                                    .ok()
                                    .filter(|ticks| *ticks > 0)
                                    .map(|ticks| (ticks / 10) as u64)
                                    .or(fallback_duration);
                                (ts, dur)
                            };
                            if self.picture.width > 0 && self.picture.height > 0 {
                                let surface = self.frame_on_gpu(&sample)?;
                                let bgra = if surface.is_some() {
                                    Vec::new()
                                } else {
                                    // safety: the sample is still held
                                    let contiguous = unsafe { sample.ConvertToContiguousBuffer() }
                                        .map_err(text)?;
                                    self.copy_sample_bgra(&contiguous)?
                                };
                                out.push(DecodedVideoFrame {
                                    timestamp_us: ts_us,
                                    duration_us: dur_us,
                                    frame: VideoFrame {
                                        time: ts_us as f64 / 1_000_000.0,
                                        width: self.picture.width,
                                        height: self.picture.height,
                                        bgra,
                                        surface: surface
                                            .map(|picture| picture as Arc<dyn VideoSurface>),
                                    },
                                });
                            }
                        }
                    }
                    Err(err) if err.code() == MF_E_TRANSFORM_STREAM_CHANGE => {
                        self.select_output_type()?;
                    }
                    Err(err) if err.code() == MF_E_TRANSFORM_NEED_MORE_INPUT => {
                        break;
                    }
                    Err(err) => return Err(text(err)),
                }
            }
            Ok(())
        }
    }

    impl VideoPacketDecoder for MfPacketDecoder {
        fn decode(&mut self, chunk: &EncodedVideoChunk) -> Result<Vec<DecodedVideoFrame>, String> {
            let payload = annexb::to_annexb(
                &chunk.data,
                self.avcc.as_ref(),
                chunk.kind == EncodedChunkKind::Key,
            )?;
            let len = u32::try_from(payload.len())
                .map_err(|_| "encoded video chunk exceeds u32 byte length".to_string())?;
            let (sample, buffer) = self.make_sample(len)?;
            // safety: locks fresh mf memory buffer, copies exact payload bytes, sets timestamps
            unsafe {
                let mut ptr = std::ptr::null_mut();
                buffer.Lock(&mut ptr, None, None).map_err(text)?;
                std::ptr::copy_nonoverlapping(payload.as_ptr(), ptr, payload.len());
                buffer.Unlock().map_err(text)?;
                buffer.SetCurrentLength(len).map_err(text)?;
                let _ = sample.SetSampleTime(chunk.timestamp_us.saturating_mul(10));
                if let Some(dur) = chunk.duration_us {
                    let _ = sample.SetSampleDuration((dur.min(i64::MAX as u64 / 10) as i64) * 10);
                }
                if chunk.kind == EncodedChunkKind::Key {
                    let _ = sample.SetUINT32(&MFSampleExtension_CleanPoint, 1);
                }
            }
            let mut frames = Vec::new();
            // safety: submits encoded sample; if output queue is full, drains and retries once
            let first = unsafe { self.transform.ProcessInput(0, &sample, 0) };
            match first {
                Ok(()) => {}
                Err(err) if err.code() == MF_E_NOTACCEPTING => {
                    self.drain_output(chunk.timestamp_us, chunk.duration_us, &mut frames)?;
                    unsafe {
                        self.transform.ProcessInput(0, &sample, 0).map_err(text)?;
                    }
                }
                Err(err) => return Err(text(err)),
            }
            self.drain_output(chunk.timestamp_us, chunk.duration_us, &mut frames)?;
            Ok(frames)
        }

        fn flush(&mut self) -> Result<Vec<DecodedVideoFrame>, String> {
            let mut frames = Vec::new();
            // safety: drains buffered frames then flushes state for subsequent keyframes
            unsafe {
                let _ = self.transform.ProcessMessage(MFT_MESSAGE_COMMAND_DRAIN, 0);
            }
            self.drain_output(0, None, &mut frames)?;
            unsafe {
                let _ = self.transform.ProcessMessage(MFT_MESSAGE_COMMAND_FLUSH, 0);
                let _ = self
                    .transform
                    .ProcessMessage(MFT_MESSAGE_NOTIFY_START_OF_STREAM, 0);
            }
            Ok(frames)
        }

        fn reset(&mut self) -> Result<(), String> {
            // safety: flushes decoder buffers on the owning worker thread
            unsafe {
                let _ = self.transform.ProcessMessage(MFT_MESSAGE_COMMAND_FLUSH, 0);
                let _ = self
                    .transform
                    .ProcessMessage(MFT_MESSAGE_NOTIFY_START_OF_STREAM, 0);
            }
            Ok(())
        }
    }

    pub(super) struct MfAudioPacketDecoder {
        transform: IMFTransform,
        mf: &'static MfPlat,
        sample_rate: u32,
        channels: u32,
        output_float: bool,
        provides_samples: bool,
        min_output_bytes: u32,
        next_timestamp_us: i64,
        // declared last so the com transform drops before co-uninitialize
        _apartment: Apartment,
    }

    // safety: audio decoder queue creates, calls, and drops mf audio decoder on one worker thread
    unsafe impl Send for MfAudioPacketDecoder {}

    pub(super) fn open_audio_decoder(
        config: &AudioDecoderConfig,
    ) -> Result<Box<dyn AudioPacketDecoder>, String> {
        let codec = MediaCodec::from_rfc6381(&config.codec)
            .filter(|codec| codec.is_audio())
            .ok_or_else(|| format!("unsupported audio codec: {}", config.codec))?;
        let subtype = match codec {
            MediaCodec::Aac => MFAudioFormat_AAC,
            MediaCodec::Opus => MFAudioFormat_Opus,
            MediaCodec::Vorbis => MFAudioFormat_Vorbis,
            _ => unreachable!(),
        };
        let _apartment = apartment()?;
        let mf = mfplat()?;
        let enum_mfts = mf
            .enum_mfts
            .ok_or_else(|| "MFTEnumEx was not found".to_string())?;
        if mf.create_sample.is_none() || mf.create_memory_buffer.is_none() {
            return Err("MFCreateSample or MFCreateMemoryBuffer was not found".to_string());
        }
        let input_info = MFT_REGISTER_TYPE_INFO {
            guidMajorType: MFMediaType_Audio,
            guidSubtype: subtype,
        };
        let flags = (MFT_ENUM_FLAG_SYNCMFT.0
            | MFT_ENUM_FLAG_LOCALMFT.0
            | MFT_ENUM_FLAG_SORTANDFILTER.0) as u32;
        let mut activates: *mut *mut c_void = std::ptr::null_mut();
        let mut count = 0u32;
        // safety: input_info and out pointers are valid locals; all returned activates are released below
        let hr = unsafe {
            enum_mfts(
                MFT_CATEGORY_AUDIO_DECODER,
                flags,
                &input_info,
                std::ptr::null(),
                &mut activates,
                &mut count,
            )
        };
        let mut transform: Option<IMFTransform> = None;
        if !activates.is_null() {
            // safety: mftenumex allocated count imfactivate pointers via cotaskmemalloc
            unsafe {
                for idx in 0..count as usize {
                    let raw = *activates.add(idx);
                    if !raw.is_null() {
                        let activate = IMFActivate::from_raw(raw);
                        if transform.is_none()
                            && let Ok(found) = activate.ActivateObject::<IMFTransform>()
                        {
                            transform = Some(found);
                        }
                    }
                }
                CoTaskMemFree(Some(activates.cast()));
            }
        }
        hr.ok().map_err(text)?;
        let transform = transform
            .ok_or_else(|| format!("no media foundation audio decoder mft for {codec:?}"))?;

        let user_data = match codec {
            MediaCodec::Aac => audio_config::build_aac_mf_user_data(
                config.sample_rate,
                config.number_of_channels,
                config.description.as_deref(),
            )?,
            MediaCodec::Opus => audio_config::build_opus_head(
                config.sample_rate,
                config.number_of_channels,
                config.description.as_deref(),
            )?,
            MediaCodec::Vorbis => {
                let headers = config.vorbis_headers().ok_or("invalid vorbis headers")?;
                let mut bytes = Vec::new();
                for value in [config.number_of_channels, config.sample_rate, 32] {
                    bytes.extend_from_slice(&value.to_le_bytes());
                }
                for header in headers {
                    bytes.extend_from_slice(&(header.len() as u32).to_le_bytes());
                }
                for header in headers {
                    bytes.extend_from_slice(header);
                }
                bytes
            }
            _ => unreachable!(),
        };

        // safety: configures newly activated audio decoder mft on the current mta thread
        unsafe {
            let mut raw_input: *mut c_void = std::ptr::null_mut();
            (mf.create_media_type)(&mut raw_input).ok().map_err(text)?;
            let input_type = (!raw_input.is_null())
                .then(|| IMFMediaType::from_raw(raw_input))
                .ok_or("media foundation gave no audio input media type")?;
            input_type
                .SetGUID(&MF_MT_MAJOR_TYPE, &MFMediaType_Audio)
                .map_err(text)?;
            input_type.SetGUID(&MF_MT_SUBTYPE, &subtype).map_err(text)?;
            input_type
                .SetUINT32(&MF_MT_AUDIO_SAMPLES_PER_SECOND, config.sample_rate)
                .map_err(text)?;
            input_type
                .SetUINT32(&MF_MT_AUDIO_NUM_CHANNELS, config.number_of_channels)
                .map_err(text)?;
            if codec == MediaCodec::Aac {
                input_type
                    .SetUINT32(&MF_MT_AAC_PAYLOAD_TYPE, 0)
                    .map_err(text)?;
                let _ = input_type.SetUINT32(&MF_MT_AAC_AUDIO_PROFILE_LEVEL_INDICATION, 0xFE);
            } else {
                let _ = input_type.SetUINT32(&MF_MT_AUDIO_BITS_PER_SAMPLE, 16);
            }
            input_type
                .SetBlob(&MF_MT_USER_DATA, &user_data)
                .map_err(text)?;
            transform.SetInputType(0, &input_type, 0).map_err(text)?;
        }

        let mut decoder = MfAudioPacketDecoder {
            transform,
            mf,
            sample_rate: config.sample_rate,
            channels: config.number_of_channels,
            output_float: true,
            provides_samples: false,
            min_output_bytes: 0,
            next_timestamp_us: 0,
            _apartment,
        };
        decoder.select_output_type()?;
        // safety: notifies the audio mft that streaming is starting on this thread
        unsafe {
            let _ = decoder
                .transform
                .ProcessMessage(MFT_MESSAGE_NOTIFY_BEGIN_STREAMING, 0);
            let _ = decoder
                .transform
                .ProcessMessage(MFT_MESSAGE_NOTIFY_START_OF_STREAM, 0);
        }
        Ok(Box::new(decoder))
    }

    impl MfAudioPacketDecoder {
        fn select_output_type(&mut self) -> Result<(), String> {
            // safety: queries available uncompressed audio output media types on stream 0
            unsafe {
                let mut float_candidate = None;
                let mut pcm16_candidate = None;
                for index in 0..64u32 {
                    let Ok(candidate) = self.transform.GetOutputAvailableType(0, index) else {
                        break;
                    };
                    let Ok(subtype) = candidate.GetGUID(&MF_MT_SUBTYPE) else {
                        continue;
                    };
                    let bits = candidate
                        .GetUINT32(&MF_MT_AUDIO_BITS_PER_SAMPLE)
                        .unwrap_or(0);
                    if subtype == MFAudioFormat_Float
                        && (bits == 0 || bits == 32)
                        && float_candidate.is_none()
                    {
                        float_candidate = Some(candidate);
                        break;
                    }
                    if subtype == MFAudioFormat_PCM && bits == 16 && pcm16_candidate.is_none() {
                        pcm16_candidate = Some(candidate);
                    }
                }
                let chosen = float_candidate
                    .or(pcm16_candidate)
                    .ok_or("media foundation audio decoder exposed neither f32 nor pcm16 output")?;
                self.transform.SetOutputType(0, &chosen, 0).map_err(text)?;
                let current = self.transform.GetOutputCurrentType(0).unwrap_or(chosen);
                let subtype = current.GetGUID(&MF_MT_SUBTYPE).ok();
                self.output_float = subtype == Some(MFAudioFormat_Float);
                if let Ok(rate) = current.GetUINT32(&MF_MT_AUDIO_SAMPLES_PER_SECOND)
                    && rate > 0
                {
                    self.sample_rate = rate;
                }
                if let Ok(channels) = current.GetUINT32(&MF_MT_AUDIO_NUM_CHANNELS)
                    && channels > 0
                {
                    self.channels = channels;
                }
                let stream_info = self.transform.GetOutputStreamInfo(0).map_err(text)?;
                let provides = (MFT_OUTPUT_STREAM_PROVIDES_SAMPLES.0
                    | MFT_OUTPUT_STREAM_CAN_PROVIDE_SAMPLES.0)
                    as u32;
                self.provides_samples = (stream_info.dwFlags & provides) != 0;
                self.min_output_bytes = stream_info.cbSize;
            }
            Ok(())
        }

        fn make_sample(&self, capacity: u32) -> Result<(IMFSample, IMFMediaBuffer), String> {
            let create_sample = self
                .mf
                .create_sample
                .ok_or_else(|| "MFCreateSample unavailable".to_string())?;
            let create_buffer = self
                .mf
                .create_memory_buffer
                .ok_or_else(|| "MFCreateMemoryBuffer unavailable".to_string())?;
            // safety: creates a fresh com sample and contiguous memory buffer via mfplat
            unsafe {
                let mut raw_sample: *mut c_void = std::ptr::null_mut();
                create_sample(&mut raw_sample).ok().map_err(text)?;
                let sample = (!raw_sample.is_null())
                    .then(|| IMFSample::from_raw(raw_sample))
                    .ok_or("MFCreateSample returned null")?;
                let mut raw_buffer: *mut c_void = std::ptr::null_mut();
                create_buffer(capacity, &mut raw_buffer)
                    .ok()
                    .map_err(text)?;
                let buffer = (!raw_buffer.is_null())
                    .then(|| IMFMediaBuffer::from_raw(raw_buffer))
                    .ok_or("MFCreateMemoryBuffer returned null")?;
                sample.AddBuffer(&buffer).map_err(text)?;
                Ok((sample, buffer))
            }
        }

        fn drain_output(
            &mut self,
            fallback_ts: Option<i64>,
            out: &mut Vec<DecodedAudioData>,
        ) -> Result<(), String> {
            const MAX_DRAIN_ITERS: usize = 256;
            for _ in 0..MAX_DRAIN_ITERS {
                let allocated = if self.provides_samples {
                    None
                } else {
                    let cap = self
                        .min_output_bytes
                        .max(self.channels.saturating_mul(8192).saturating_mul(4))
                        .max(16_384);
                    Some(self.make_sample(cap)?.0)
                };
                let mut output_buf = [MFT_OUTPUT_DATA_BUFFER {
                    dwStreamID: 0,
                    pSample: ManuallyDrop::new(allocated),
                    dwStatus: 0,
                    pEvents: ManuallyDrop::new(None),
                }];
                let mut status = 0u32;
                // safety: output_buf points to a live stack array and both manuallydrop fields are taken below
                let result = unsafe {
                    self.transform
                        .ProcessOutput(0, &mut output_buf, &mut status)
                };
                let [buf] = output_buf;
                let sample = ManuallyDrop::into_inner(buf.pSample);
                let _events = ManuallyDrop::into_inner(buf.pEvents);
                match result {
                    Ok(()) => {
                        if let Some(sample) = sample {
                            // safety: sample is owned locally and locked briefly to copy pcm samples
                            let (ts_us, samples) = unsafe {
                                let ts = sample
                                    .GetSampleTime()
                                    .ok()
                                    .map(|ticks| ticks / 10)
                                    .or(fallback_ts)
                                    .unwrap_or(self.next_timestamp_us);
                                let contiguous =
                                    sample.ConvertToContiguousBuffer().map_err(text)?;
                                let mut ptr = std::ptr::null_mut();
                                let mut len = 0u32;
                                contiguous
                                    .Lock(&mut ptr, None, Some(&mut len))
                                    .map_err(text)?;
                                let decoded = if !ptr.is_null() && len > 0 {
                                    let bytes = std::slice::from_raw_parts(ptr, len as usize);
                                    if self.output_float {
                                        bytes
                                            .as_chunks::<4>()
                                            .0
                                            .iter()
                                            .map(|&word| f32::from_le_bytes(word))
                                            .collect::<Vec<f32>>()
                                    } else {
                                        audio_config::pcm16_le_to_f32(bytes)
                                    }
                                } else {
                                    Vec::new()
                                };
                                contiguous.Unlock().map_err(text)?;
                                (ts, decoded)
                            };
                            if !samples.is_empty() {
                                let data = DecodedAudioData::from_interleaved(
                                    ts_us,
                                    self.sample_rate,
                                    self.channels,
                                    samples,
                                );
                                self.next_timestamp_us =
                                    ts_us.saturating_add(data.duration_us as i64);
                                out.push(data);
                            }
                        }
                    }
                    Err(err) if err.code() == MF_E_TRANSFORM_STREAM_CHANGE => {
                        self.select_output_type()?;
                    }
                    Err(err) if err.code() == MF_E_TRANSFORM_NEED_MORE_INPUT => {
                        break;
                    }
                    Err(err) => return Err(text(err)),
                }
            }
            Ok(())
        }
    }

    impl AudioPacketDecoder for MfAudioPacketDecoder {
        fn decode(&mut self, chunk: &EncodedAudioChunk) -> Result<Vec<DecodedAudioData>, String> {
            if chunk.data.is_empty() {
                return Err("encoded audio chunk data must not be empty".to_string());
            }
            let len = u32::try_from(chunk.data.len())
                .map_err(|_| "encoded audio chunk exceeds u32 byte length".to_string())?;
            let (sample, buffer) = self.make_sample(len)?;
            // safety: locks fresh mf memory buffer, copies exact payload bytes, sets timestamps
            unsafe {
                let mut ptr = std::ptr::null_mut();
                buffer.Lock(&mut ptr, None, None).map_err(text)?;
                std::ptr::copy_nonoverlapping(chunk.data.as_ptr(), ptr, chunk.data.len());
                buffer.Unlock().map_err(text)?;
                buffer.SetCurrentLength(len).map_err(text)?;
                let _ = sample.SetSampleTime(chunk.timestamp_us.saturating_mul(10));
                if let Some(dur) = chunk.duration_us {
                    let _ = sample.SetSampleDuration((dur.min(i64::MAX as u64 / 10) as i64) * 10);
                }
                if chunk.kind == EncodedChunkKind::Key {
                    let _ = sample.SetUINT32(&MFSampleExtension_CleanPoint, 1);
                }
            }
            let mut frames = Vec::new();
            // safety: submits encoded audio sample; if output queue is full, drains and retries once
            let first = unsafe { self.transform.ProcessInput(0, &sample, 0) };
            match first {
                Ok(()) => {}
                Err(err) if err.code() == MF_E_NOTACCEPTING => {
                    self.drain_output(Some(chunk.timestamp_us), &mut frames)?;
                    unsafe {
                        self.transform.ProcessInput(0, &sample, 0).map_err(text)?;
                    }
                }
                Err(err) => return Err(text(err)),
            }
            self.drain_output(Some(chunk.timestamp_us), &mut frames)?;
            Ok(frames)
        }

        fn flush(&mut self) -> Result<Vec<DecodedAudioData>, String> {
            let mut frames = Vec::new();
            // safety: drains buffered audio frames then resets transform for subsequent stream
            unsafe {
                let _ = self.transform.ProcessMessage(MFT_MESSAGE_COMMAND_DRAIN, 0);
            }
            self.drain_output(None, &mut frames)?;
            unsafe {
                let _ = self.transform.ProcessMessage(MFT_MESSAGE_COMMAND_FLUSH, 0);
                let _ = self
                    .transform
                    .ProcessMessage(MFT_MESSAGE_NOTIFY_START_OF_STREAM, 0);
            }
            Ok(frames)
        }

        fn reset(&mut self) -> Result<(), String> {
            self.next_timestamp_us = 0;
            // safety: flushes decoder buffers on the owning worker thread
            unsafe {
                let _ = self.transform.ProcessMessage(MFT_MESSAGE_COMMAND_FLUSH, 0);
                let _ = self
                    .transform
                    .ProcessMessage(MFT_MESSAGE_NOTIFY_START_OF_STREAM, 0);
            }
            Ok(())
        }
    }

    pub(super) fn encoder_capability_matrix() -> CodecCapabilityMatrix {
        static MATRIX: OnceLock<CodecCapabilityMatrix> = OnceLock::new();
        *MATRIX.get_or_init(|| {
            let Ok(_apartment) = apartment() else {
                return CodecCapabilityMatrix::default();
            };
            let Ok(mf) = mfplat() else {
                return CodecCapabilityMatrix::default();
            };
            let Some(enum_mfts) = mf.enum_mfts else {
                return CodecCapabilityMatrix::default();
            };
            let sw_flags = (MFT_ENUM_FLAG_SYNCMFT.0
                | MFT_ENUM_FLAG_LOCALMFT.0
                | MFT_ENUM_FLAG_SORTANDFILTER.0) as u32;
            let has_encoder = |category: GUID, major: GUID, subtype: GUID, flags: u32| -> bool {
                let output = MFT_REGISTER_TYPE_INFO {
                    guidMajorType: major,
                    guidSubtype: subtype,
                };
                let mut activates: *mut *mut c_void = std::ptr::null_mut();
                let mut count = 0u32;
                // safety: output and out pointers are valid locals; returned com array is freed below
                let hr = unsafe {
                    enum_mfts(
                        category,
                        flags,
                        std::ptr::null(),
                        &output,
                        &mut activates,
                        &mut count,
                    )
                };
                if !activates.is_null() {
                    // safety: mftenumex allocated count imfactivate pointers via cotaskmemalloc
                    unsafe {
                        for idx in 0..count as usize {
                            let raw = *activates.add(idx);
                            if !raw.is_null() {
                                drop(IMFActivate::from_raw(raw));
                            }
                        }
                        CoTaskMemFree(Some(activates.cast()));
                    }
                }
                hr.is_ok() && count > 0
            };
            let detail = |category: GUID, major: GUID, subtype: GUID| CodecCapabilityDetail {
                software: has_encoder(category, major, subtype, sw_flags),
                // hardware encoders are asynchronous, which open_video_encoder does not drive
                hardware: false,
            };
            CodecCapabilityMatrix {
                h264: detail(
                    MFT_CATEGORY_VIDEO_ENCODER,
                    MFMediaType_Video,
                    MFVideoFormat_H264,
                ),
                hevc: detail(
                    MFT_CATEGORY_VIDEO_ENCODER,
                    MFMediaType_Video,
                    MFVideoFormat_HEVC,
                ),
                vp9: detail(
                    MFT_CATEGORY_VIDEO_ENCODER,
                    MFMediaType_Video,
                    MFVideoFormat_VP90,
                ),
                av1: detail(
                    MFT_CATEGORY_VIDEO_ENCODER,
                    MFMediaType_Video,
                    MFVideoFormat_AV1,
                ),
                opus: detail(
                    MFT_CATEGORY_AUDIO_ENCODER,
                    MFMediaType_Audio,
                    MFAudioFormat_Opus,
                ),
                aac: detail(
                    MFT_CATEGORY_AUDIO_ENCODER,
                    MFMediaType_Audio,
                    MFAudioFormat_AAC,
                ),
                ..Default::default()
            }
        })
    }

    fn activate_sync_encoder_mft(
        mf: &'static MfPlat,
        category: GUID,
        major: GUID,
        subtype: GUID,
        codec: MediaCodec,
    ) -> Result<IMFTransform, String> {
        let enum_mfts = mf
            .enum_mfts
            .ok_or_else(|| "MFTEnumEx was not found".to_string())?;
        let output_info = MFT_REGISTER_TYPE_INFO {
            guidMajorType: major,
            guidSubtype: subtype,
        };
        let flags = (MFT_ENUM_FLAG_SYNCMFT.0
            | MFT_ENUM_FLAG_LOCALMFT.0
            | MFT_ENUM_FLAG_SORTANDFILTER.0) as u32;
        let mut activates: *mut *mut c_void = std::ptr::null_mut();
        let mut count = 0u32;
        // safety: output_info and out pointers are valid locals; all returned activates are released below
        let hr = unsafe {
            enum_mfts(
                category,
                flags,
                std::ptr::null(),
                &output_info,
                &mut activates,
                &mut count,
            )
        };
        let mut transform: Option<IMFTransform> = None;
        if !activates.is_null() {
            // safety: mftenumex allocated count imfactivate pointers via cotaskmemalloc
            unsafe {
                for idx in 0..count as usize {
                    let raw = *activates.add(idx);
                    if !raw.is_null() {
                        let activate = IMFActivate::from_raw(raw);
                        if transform.is_none()
                            && let Ok(found) = activate.ActivateObject::<IMFTransform>()
                        {
                            transform = Some(found);
                        }
                    }
                }
                CoTaskMemFree(Some(activates.cast()));
            }
        }
        hr.ok().map_err(text)?;
        transform
            .ok_or_else(|| format!("no synchronous media foundation encoder mft for {codec:?}"))
    }

    fn annexb_contains_idr(bytes: &[u8]) -> bool {
        let mut i = 0usize;
        while i + 3 < bytes.len() {
            if bytes[i] == 0 && bytes[i + 1] == 0 {
                let nal_pos = if bytes[i + 2] == 1 {
                    Some(i + 3)
                } else if i + 4 < bytes.len() && bytes[i + 2] == 0 && bytes[i + 3] == 1 {
                    Some(i + 4)
                } else {
                    None
                };
                if let Some(pos) = nal_pos {
                    if let Some(&hdr) = bytes.get(pos)
                        && (hdr & 0x1f) == 5
                    {
                        return true;
                    }
                    i = pos;
                    continue;
                }
            }
            i += 1;
        }
        false
    }

    pub(super) struct MfVideoPacketEncoder {
        transform: IMFTransform,
        mf: &'static MfPlat,
        codec_str: String,
        width: u32,
        height: u32,
        default_duration_us: u64,
        provides_samples: bool,
        min_output_bytes: u32,
        emitted_config: bool,
        // declared last so the com transform drops before co-uninitialize
        _apartment: Apartment,
    }

    // safety: video encoder host creates, calls, and drops mf video encoder on one worker thread
    unsafe impl Send for MfVideoPacketEncoder {}

    // false when the encoder has no such setting
    fn set_encoder_value(transform: &IMFTransform, setting: &GUID, value: u32) -> bool {
        let Ok(codec_api) = transform.cast::<ICodecAPI>() else {
            return false;
        };
        let value = VARIANT {
            Anonymous: VARIANT_0 {
                Anonymous: ManuallyDrop::new(VARIANT_0_0 {
                    vt: VT_UI4,
                    wReserved1: 0,
                    wReserved2: 0,
                    wReserved3: 0,
                    Anonymous: VARIANT_0_0_0 { ulVal: value },
                }),
            },
        };
        // safety: the setting and its plain integer variant outlive the call
        unsafe { codec_api.SetValue(setting, &value) }.is_ok()
    }

    // the profile a codec string such as avc1.42E01E asks for
    fn h264_profile(codec: &str) -> eAVEncH264VProfile {
        let profile = codec
            .split_once('.')
            .and_then(|(_, detail)| detail.get(..2))
            .and_then(|digits| u8::from_str_radix(digits, 16).ok());
        match profile {
            Some(0x42) => eAVEncH264VProfile_Base,
            Some(0x64) => eAVEncH264VProfile_High,
            _ => eAVEncH264VProfile_Main,
        }
    }

    pub(super) fn open_video_encoder(
        config: &VideoEncoderConfig,
    ) -> Result<Box<dyn VideoPacketEncoder>, String> {
        let codec = MediaCodec::from_rfc6381(&config.codec)
            .filter(|codec| codec.is_video())
            .ok_or_else(|| format!("unsupported video encoder codec: {}", config.codec))?;
        let subtype = match codec {
            MediaCodec::H264 => MFVideoFormat_H264,
            MediaCodec::Hevc => MFVideoFormat_HEVC,
            MediaCodec::Vp9 => MFVideoFormat_VP90,
            MediaCodec::Av1 => MFVideoFormat_AV1,
            _ => return Err(format!("unsupported video encoder: {codec:?}")),
        };
        let _apartment = apartment()?;
        let mf = mfplat()?;
        if mf.create_sample.is_none() || mf.create_memory_buffer.is_none() {
            return Err("MFCreateSample or MFCreateMemoryBuffer was not found".to_string());
        }
        let transform = activate_sync_encoder_mft(
            mf,
            MFT_CATEGORY_VIDEO_ENCODER,
            MFMediaType_Video,
            subtype,
            codec,
        )?;
        // packets leave in display order, as a page's muxer expects
        set_encoder_value(&transform, &CODECAPI_AVEncMPVDefaultBPictureCount, 0);
        let fps = config.framerate.unwrap_or(30.0).clamp(1.0, 240.0).round() as u32;
        let bitrate = config
            .bitrate
            .unwrap_or_else(|| {
                (u64::from(config.width) * u64::from(config.height) * 4).clamp(250_000, 8_000_000)
            })
            .min(u32::MAX as u64) as u32;
        let frame_size = (u64::from(config.width) << 32) | u64::from(config.height);
        let frame_rate = (u64::from(fps) << 32) | 1u64;

        // safety: configures mf video encoder output type before input type per media foundation rules
        let (provides_samples, min_output_bytes) = unsafe {
            let mut raw_out: *mut c_void = std::ptr::null_mut();
            (mf.create_media_type)(&mut raw_out).ok().map_err(text)?;
            let out_type = (!raw_out.is_null())
                .then(|| IMFMediaType::from_raw(raw_out))
                .ok_or("media foundation gave no encoder output type")?;
            out_type
                .SetGUID(&MF_MT_MAJOR_TYPE, &MFMediaType_Video)
                .map_err(text)?;
            out_type.SetGUID(&MF_MT_SUBTYPE, &subtype).map_err(text)?;
            out_type
                .SetUINT32(&MF_MT_AVG_BITRATE, bitrate)
                .map_err(text)?;
            out_type
                .SetUINT32(&MF_MT_INTERLACE_MODE, MFVideoInterlace_Progressive.0 as u32)
                .map_err(text)?;
            out_type
                .SetUINT64(&MF_MT_FRAME_SIZE, frame_size)
                .map_err(text)?;
            out_type
                .SetUINT64(&MF_MT_FRAME_RATE, frame_rate)
                .map_err(text)?;
            if codec == MediaCodec::H264 {
                let profile = h264_profile(&config.codec);
                let _ = out_type.SetUINT32(&MF_MT_MPEG2_PROFILE, profile.0 as u32);
                if transform.SetOutputType(0, &out_type, 0).is_err() {
                    let _ =
                        out_type.SetUINT32(&MF_MT_MPEG2_PROFILE, eAVEncH264VProfile_Base.0 as u32);
                    transform.SetOutputType(0, &out_type, 0).map_err(text)?;
                }
            } else {
                transform.SetOutputType(0, &out_type, 0).map_err(text)?;
            }

            let mut raw_in: *mut c_void = std::ptr::null_mut();
            (mf.create_media_type)(&mut raw_in).ok().map_err(text)?;
            let in_type = (!raw_in.is_null())
                .then(|| IMFMediaType::from_raw(raw_in))
                .ok_or("media foundation gave no encoder input type")?;
            in_type
                .SetGUID(&MF_MT_MAJOR_TYPE, &MFMediaType_Video)
                .map_err(text)?;
            in_type
                .SetGUID(&MF_MT_SUBTYPE, &MFVideoFormat_NV12)
                .map_err(text)?;
            in_type
                .SetUINT32(&MF_MT_INTERLACE_MODE, MFVideoInterlace_Progressive.0 as u32)
                .map_err(text)?;
            in_type
                .SetUINT64(&MF_MT_FRAME_SIZE, frame_size)
                .map_err(text)?;
            in_type
                .SetUINT64(&MF_MT_FRAME_RATE, frame_rate)
                .map_err(text)?;
            transform.SetInputType(0, &in_type, 0).map_err(text)?;

            let stream_info = transform.GetOutputStreamInfo(0).map_err(text)?;
            let provides = (MFT_OUTPUT_STREAM_PROVIDES_SAMPLES.0
                | MFT_OUTPUT_STREAM_CAN_PROVIDE_SAMPLES.0) as u32;
            let _ = transform.ProcessMessage(MFT_MESSAGE_NOTIFY_BEGIN_STREAMING, 0);
            let _ = transform.ProcessMessage(MFT_MESSAGE_NOTIFY_START_OF_STREAM, 0);
            ((stream_info.dwFlags & provides) != 0, stream_info.cbSize)
        };

        Ok(Box::new(MfVideoPacketEncoder {
            transform,
            mf,
            codec_str: config.codec.clone(),
            width: config.width,
            height: config.height,
            default_duration_us: 1_000_000 / u64::from(fps.max(1)),
            provides_samples,
            min_output_bytes,
            emitted_config: false,
            _apartment,
        }))
    }

    impl MfVideoPacketEncoder {
        fn make_sample(&self, capacity: u32) -> Result<(IMFSample, IMFMediaBuffer), String> {
            let create_sample = self
                .mf
                .create_sample
                .ok_or_else(|| "MFCreateSample unavailable".to_string())?;
            let create_buffer = self
                .mf
                .create_memory_buffer
                .ok_or_else(|| "MFCreateMemoryBuffer unavailable".to_string())?;
            // safety: creates a fresh com sample and memory buffer via mfplat
            unsafe {
                let mut raw_sample: *mut c_void = std::ptr::null_mut();
                create_sample(&mut raw_sample).ok().map_err(text)?;
                let sample = (!raw_sample.is_null())
                    .then(|| IMFSample::from_raw(raw_sample))
                    .ok_or("MFCreateSample returned null")?;
                let mut raw_buffer: *mut c_void = std::ptr::null_mut();
                create_buffer(capacity, &mut raw_buffer)
                    .ok()
                    .map_err(text)?;
                let buffer = (!raw_buffer.is_null())
                    .then(|| IMFMediaBuffer::from_raw(raw_buffer))
                    .ok_or("MFCreateMemoryBuffer returned null")?;
                sample.AddBuffer(&buffer).map_err(text)?;
                Ok((sample, buffer))
            }
        }

        fn drain_output(
            &mut self,
            fallback_ts: i64,
            out: &mut Vec<EncodedVideoPacket>,
        ) -> Result<(), String> {
            const MAX_DRAIN: usize = 128;
            for _ in 0..MAX_DRAIN {
                let allocated = if self.provides_samples {
                    None
                } else {
                    let cap = self
                        .min_output_bytes
                        .max(self.width.saturating_mul(self.height).saturating_mul(2))
                        .max(65_536);
                    Some(self.make_sample(cap)?.0)
                };
                let mut output_buf = [MFT_OUTPUT_DATA_BUFFER {
                    dwStreamID: 0,
                    pSample: ManuallyDrop::new(allocated),
                    dwStatus: 0,
                    pEvents: ManuallyDrop::new(None),
                }];
                let mut status = 0u32;
                // safety: output_buf points to a live stack array and both manuallydrop fields are taken below
                let result = unsafe {
                    self.transform
                        .ProcessOutput(0, &mut output_buf, &mut status)
                };
                let [buf] = output_buf;
                let sample = ManuallyDrop::into_inner(buf.pSample);
                let _events = ManuallyDrop::into_inner(buf.pEvents);
                match result {
                    Ok(()) => {
                        if let Some(sample) = sample {
                            // safety: locks owned output sample briefly to copy encoded bitstream bytes
                            let (ts_us, dur_us, is_key, payload) = unsafe {
                                let ts = sample
                                    .GetSampleTime()
                                    .ok()
                                    .map(|ticks| ticks / 10)
                                    .unwrap_or(fallback_ts);
                                let dur = sample
                                    .GetSampleDuration()
                                    .ok()
                                    .filter(|&d| d > 0)
                                    .map(|d| (d / 10) as u64);
                                let clean =
                                    sample.GetUINT32(&MFSampleExtension_CleanPoint).unwrap_or(0)
                                        != 0;
                                let contiguous =
                                    sample.ConvertToContiguousBuffer().map_err(text)?;
                                let mut ptr = std::ptr::null_mut();
                                let mut len = 0u32;
                                contiguous
                                    .Lock(&mut ptr, None, Some(&mut len))
                                    .map_err(text)?;
                                let data = if !ptr.is_null() && len > 0 {
                                    std::slice::from_raw_parts(ptr, len as usize).to_vec()
                                } else {
                                    Vec::new()
                                };
                                contiguous.Unlock().map_err(text)?;
                                (ts, dur, clean || annexb_contains_idr(&data), data)
                            };
                            if !payload.is_empty() {
                                let decoder_config = if !self.emitted_config {
                                    self.emitted_config = true;
                                    Some(VideoDecoderConfig {
                                        codec: self.codec_str.clone(),
                                        coded_width: Some(self.width),
                                        coded_height: Some(self.height),
                                        description: None,
                                        hardware_acceleration: HardwareAcceleration::NoPreference,
                                        optimize_for_latency: true,
                                    })
                                } else {
                                    None
                                };
                                out.push(EncodedVideoPacket {
                                    chunk: EncodedVideoChunk {
                                        kind: if is_key {
                                            EncodedChunkKind::Key
                                        } else {
                                            EncodedChunkKind::Delta
                                        },
                                        timestamp_us: ts_us,
                                        duration_us: dur_us.or(Some(self.default_duration_us)),
                                        data: MediaBytes::from(payload),
                                    },
                                    decoder_config,
                                });
                            }
                        }
                    }
                    Err(err) if err.code() == MF_E_TRANSFORM_STREAM_CHANGE => {
                        // safety: refresh output stream requirements after format negotiation
                        if let Ok(info) = unsafe { self.transform.GetOutputStreamInfo(0) } {
                            self.min_output_bytes = info.cbSize;
                        }
                    }
                    Err(err) if err.code() == MF_E_TRANSFORM_NEED_MORE_INPUT => break,
                    Err(err) => return Err(text(err)),
                }
            }
            Ok(())
        }
    }

    impl VideoPacketEncoder for MfVideoPacketEncoder {
        fn encode(
            &mut self,
            frame: &VideoFrame,
            timestamp_us: i64,
            duration_us: Option<u64>,
            options: VideoEncodeOptions,
        ) -> Result<Vec<EncodedVideoPacket>, String> {
            let (w, h) = (self.width as usize, self.height as usize);
            let nv12 = yuv_encode::bgra_to_nv12(&frame.bgra, w, h);
            let len = u32::try_from(nv12.len())
                .map_err(|_| "nv12 input frame exceeds u32 byte length".to_string())?;
            let (sample, buffer) = self.make_sample(len)?;
            // safety: copies packed nv12 frame bytes into fresh mf sample and optionally requests idr
            unsafe {
                let mut ptr = std::ptr::null_mut();
                buffer.Lock(&mut ptr, None, None).map_err(text)?;
                std::ptr::copy_nonoverlapping(nv12.as_ptr(), ptr, nv12.len());
                buffer.Unlock().map_err(text)?;
                buffer.SetCurrentLength(len).map_err(text)?;
                let _ = sample.SetSampleTime(timestamp_us.saturating_mul(10));
                let dur = duration_us.unwrap_or(self.default_duration_us);
                let _ = sample.SetSampleDuration((dur.min(i64::MAX as u64 / 10) as i64) * 10);
                if options.key_frame {
                    set_encoder_value(&self.transform, &CODECAPI_AVEncVideoForceKeyFrame, 1);
                }
            }
            let mut out = Vec::new();
            // safety: submits raw nv12 sample to mf video encoder; drains first if queue full
            let first = unsafe { self.transform.ProcessInput(0, &sample, 0) };
            match first {
                Ok(()) => {}
                Err(err) if err.code() == MF_E_NOTACCEPTING => {
                    self.drain_output(timestamp_us, &mut out)?;
                    unsafe {
                        self.transform.ProcessInput(0, &sample, 0).map_err(text)?;
                    }
                }
                Err(err) => return Err(text(err)),
            }
            self.drain_output(timestamp_us, &mut out)?;
            Ok(out)
        }

        fn flush(&mut self) -> Result<Vec<EncodedVideoPacket>, String> {
            let mut out = Vec::new();
            // safety: drains buffered frames then flushes transform for subsequent encoding
            unsafe {
                let _ = self.transform.ProcessMessage(MFT_MESSAGE_COMMAND_DRAIN, 0);
            }
            self.drain_output(0, &mut out)?;
            unsafe {
                let _ = self.transform.ProcessMessage(MFT_MESSAGE_COMMAND_FLUSH, 0);
                let _ = self
                    .transform
                    .ProcessMessage(MFT_MESSAGE_NOTIFY_START_OF_STREAM, 0);
            }
            Ok(out)
        }

        fn reset(&mut self) -> Result<(), String> {
            self.emitted_config = false;
            // safety: flushes encoder state on owning worker thread
            unsafe {
                let _ = self.transform.ProcessMessage(MFT_MESSAGE_COMMAND_FLUSH, 0);
                let _ = self
                    .transform
                    .ProcessMessage(MFT_MESSAGE_NOTIFY_START_OF_STREAM, 0);
            }
            Ok(())
        }

        fn reconfigure_bitrate(&mut self, bitrate: u64) -> Result<bool, String> {
            let clamped = bitrate.clamp(1, u32::MAX as u64) as u32;
            Ok(set_encoder_value(
                &self.transform,
                &CODECAPI_AVEncCommonMeanBitRate,
                clamped,
            ))
        }
    }

    pub(super) struct MfAudioPacketEncoder {
        transform: IMFTransform,
        mf: &'static MfPlat,
        codec_str: String,
        sample_rate: u32,
        channels: u32,
        description: Option<MediaBytes>,
        provides_samples: bool,
        min_output_bytes: u32,
        emitted_config: bool,
        next_timestamp_us: i64,
        // declared last so the com transform drops before co-uninitialize
        _apartment: Apartment,
    }

    // safety: audio encoder host creates, calls, and drops mf audio encoder on one worker thread
    unsafe impl Send for MfAudioPacketEncoder {}

    pub(super) fn open_audio_encoder(
        config: &AudioEncoderConfig,
    ) -> Result<Box<dyn AudioPacketEncoder>, String> {
        let codec = MediaCodec::from_rfc6381(&config.codec)
            .filter(|codec| codec.is_audio())
            .ok_or_else(|| format!("unsupported audio encoder codec: {}", config.codec))?;
        let subtype = match codec {
            MediaCodec::Aac => MFAudioFormat_AAC,
            MediaCodec::Opus => MFAudioFormat_Opus,
            _ => return Err(format!("unsupported audio encoder: {codec:?}")),
        };
        let _apartment = apartment()?;
        let mf = mfplat()?;
        if mf.create_sample.is_none() || mf.create_memory_buffer.is_none() {
            return Err("MFCreateSample or MFCreateMemoryBuffer was not found".to_string());
        }
        let transform = activate_sync_encoder_mft(
            mf,
            MFT_CATEGORY_AUDIO_ENCODER,
            MFMediaType_Audio,
            subtype,
            codec,
        )?;
        let channels = config.number_of_channels;
        let sample_rate = config.sample_rate;
        let block_align = channels.saturating_mul(2);
        let pcm_bytes_per_sec = sample_rate.saturating_mul(block_align);
        // windows aac encoder mft accepts discrete byte rates 12k, 16k, 20k, or 24k bytes/sec
        let target_bps = config.bitrate.unwrap_or(128_000);
        let aac_bytes_per_sec = match target_bps / 8 {
            0..=14_000 => 12_000u32,
            14_001..=18_000 => 16_000u32,
            18_001..=22_000 => 20_000u32,
            _ => 24_000u32,
        };

        // safety: configures pcm16 input and encoded audio output media types on newly activated mft
        let (description, provides_samples, min_output_bytes) = unsafe {
            let mut raw_in: *mut c_void = std::ptr::null_mut();
            (mf.create_media_type)(&mut raw_in).ok().map_err(text)?;
            let in_type = (!raw_in.is_null())
                .then(|| IMFMediaType::from_raw(raw_in))
                .ok_or("media foundation gave no audio encoder input type")?;
            in_type
                .SetGUID(&MF_MT_MAJOR_TYPE, &MFMediaType_Audio)
                .map_err(text)?;
            in_type
                .SetGUID(&MF_MT_SUBTYPE, &MFAudioFormat_PCM)
                .map_err(text)?;
            in_type
                .SetUINT32(&MF_MT_AUDIO_BITS_PER_SAMPLE, 16)
                .map_err(text)?;
            in_type
                .SetUINT32(&MF_MT_AUDIO_NUM_CHANNELS, channels)
                .map_err(text)?;
            in_type
                .SetUINT32(&MF_MT_AUDIO_SAMPLES_PER_SECOND, sample_rate)
                .map_err(text)?;
            in_type
                .SetUINT32(&MF_MT_AUDIO_BLOCK_ALIGNMENT, block_align)
                .map_err(text)?;
            in_type
                .SetUINT32(&MF_MT_AUDIO_AVG_BYTES_PER_SECOND, pcm_bytes_per_sec)
                .map_err(text)?;
            transform.SetInputType(0, &in_type, 0).map_err(text)?;

            let mut raw_out: *mut c_void = std::ptr::null_mut();
            (mf.create_media_type)(&mut raw_out).ok().map_err(text)?;
            let out_type = (!raw_out.is_null())
                .then(|| IMFMediaType::from_raw(raw_out))
                .ok_or("media foundation gave no audio encoder output type")?;
            out_type
                .SetGUID(&MF_MT_MAJOR_TYPE, &MFMediaType_Audio)
                .map_err(text)?;
            out_type.SetGUID(&MF_MT_SUBTYPE, &subtype).map_err(text)?;
            out_type
                .SetUINT32(&MF_MT_AUDIO_BITS_PER_SAMPLE, 16)
                .map_err(text)?;
            out_type
                .SetUINT32(&MF_MT_AUDIO_NUM_CHANNELS, channels)
                .map_err(text)?;
            out_type
                .SetUINT32(&MF_MT_AUDIO_SAMPLES_PER_SECOND, sample_rate)
                .map_err(text)?;
            out_type
                .SetUINT32(&MF_MT_AUDIO_AVG_BYTES_PER_SECOND, aac_bytes_per_sec)
                .map_err(text)?;
            if codec == MediaCodec::Aac {
                out_type
                    .SetUINT32(&MF_MT_AAC_PAYLOAD_TYPE, 0)
                    .map_err(text)?;
                out_type
                    .SetUINT32(&MF_MT_AAC_AUDIO_PROFILE_LEVEL_INDICATION, 0x29)
                    .map_err(text)?;
            }
            transform.SetOutputType(0, &out_type, 0).map_err(text)?;

            let current = transform.GetOutputCurrentType(0).unwrap_or(out_type);
            let mut desc: Option<MediaBytes> = None;
            if codec == MediaCodec::Aac {
                if let Ok(blob_len) = current.GetBlobSize(&MF_MT_USER_DATA)
                    && blob_len > 12
                {
                    let mut blob = vec![0u8; blob_len as usize];
                    if current.GetBlob(&MF_MT_USER_DATA, &mut blob, None).is_ok() {
                        desc = Some(MediaBytes::from(blob[12..].to_vec()));
                    }
                }
                if desc.is_none()
                    && let Ok(asc) = audio_config::aac_specific_config(sample_rate, channels, None)
                {
                    desc = Some(MediaBytes::from(asc));
                }
            } else if codec == MediaCodec::Opus
                && let Ok(head) = audio_config::build_opus_head(sample_rate, channels, None)
            {
                desc = Some(MediaBytes::from(head));
            }
            let stream_info = transform.GetOutputStreamInfo(0).map_err(text)?;
            let provides = (MFT_OUTPUT_STREAM_PROVIDES_SAMPLES.0
                | MFT_OUTPUT_STREAM_CAN_PROVIDE_SAMPLES.0) as u32;
            let _ = transform.ProcessMessage(MFT_MESSAGE_NOTIFY_BEGIN_STREAMING, 0);
            let _ = transform.ProcessMessage(MFT_MESSAGE_NOTIFY_START_OF_STREAM, 0);
            (
                desc,
                (stream_info.dwFlags & provides) != 0,
                stream_info.cbSize,
            )
        };

        Ok(Box::new(MfAudioPacketEncoder {
            transform,
            mf,
            codec_str: config.codec.clone(),
            sample_rate,
            channels,
            description,
            provides_samples,
            min_output_bytes,
            emitted_config: false,
            next_timestamp_us: 0,
            _apartment,
        }))
    }

    impl MfAudioPacketEncoder {
        fn make_sample(&self, capacity: u32) -> Result<(IMFSample, IMFMediaBuffer), String> {
            let create_sample = self
                .mf
                .create_sample
                .ok_or_else(|| "MFCreateSample unavailable".to_string())?;
            let create_buffer = self
                .mf
                .create_memory_buffer
                .ok_or_else(|| "MFCreateMemoryBuffer unavailable".to_string())?;
            // safety: creates a fresh com sample and contiguous memory buffer via mfplat
            unsafe {
                let mut raw_sample: *mut c_void = std::ptr::null_mut();
                create_sample(&mut raw_sample).ok().map_err(text)?;
                let sample = (!raw_sample.is_null())
                    .then(|| IMFSample::from_raw(raw_sample))
                    .ok_or("MFCreateSample returned null")?;
                let mut raw_buffer: *mut c_void = std::ptr::null_mut();
                create_buffer(capacity, &mut raw_buffer)
                    .ok()
                    .map_err(text)?;
                let buffer = (!raw_buffer.is_null())
                    .then(|| IMFMediaBuffer::from_raw(raw_buffer))
                    .ok_or("MFCreateMemoryBuffer returned null")?;
                sample.AddBuffer(&buffer).map_err(text)?;
                Ok((sample, buffer))
            }
        }

        fn drain_output(
            &mut self,
            fallback_ts: Option<i64>,
            out: &mut Vec<EncodedAudioPacket>,
        ) -> Result<(), String> {
            const MAX_DRAIN: usize = 256;
            for _ in 0..MAX_DRAIN {
                let allocated = if self.provides_samples {
                    None
                } else {
                    let cap = self.min_output_bytes.max(16_384);
                    Some(self.make_sample(cap)?.0)
                };
                let mut output_buf = [MFT_OUTPUT_DATA_BUFFER {
                    dwStreamID: 0,
                    pSample: ManuallyDrop::new(allocated),
                    dwStatus: 0,
                    pEvents: ManuallyDrop::new(None),
                }];
                let mut status = 0u32;
                // safety: output_buf points to a live stack array and both manuallydrop fields are taken below
                let result = unsafe {
                    self.transform
                        .ProcessOutput(0, &mut output_buf, &mut status)
                };
                let [buf] = output_buf;
                let sample = ManuallyDrop::into_inner(buf.pSample);
                let _events = ManuallyDrop::into_inner(buf.pEvents);
                match result {
                    Ok(()) => {
                        if let Some(sample) = sample {
                            // safety: locks owned encoded audio sample briefly to copy bitstream bytes
                            let (ts_us, dur_us, payload) = unsafe {
                                let ts = sample
                                    .GetSampleTime()
                                    .ok()
                                    .map(|ticks| ticks / 10)
                                    .or(fallback_ts)
                                    .unwrap_or(self.next_timestamp_us);
                                let dur = sample
                                    .GetSampleDuration()
                                    .ok()
                                    .filter(|&d| d > 0)
                                    .map(|d| (d / 10) as u64);
                                let contiguous =
                                    sample.ConvertToContiguousBuffer().map_err(text)?;
                                let mut ptr = std::ptr::null_mut();
                                let mut len = 0u32;
                                contiguous
                                    .Lock(&mut ptr, None, Some(&mut len))
                                    .map_err(text)?;
                                let data = if !ptr.is_null() && len > 0 {
                                    std::slice::from_raw_parts(ptr, len as usize).to_vec()
                                } else {
                                    Vec::new()
                                };
                                contiguous.Unlock().map_err(text)?;
                                (ts, dur, data)
                            };
                            if !payload.is_empty() {
                                let decoder_config = if !self.emitted_config {
                                    self.emitted_config = true;
                                    Some(AudioDecoderConfig {
                                        codec: self.codec_str.clone(),
                                        sample_rate: self.sample_rate,
                                        number_of_channels: self.channels,
                                        description: self.description.clone(),
                                    })
                                } else {
                                    None
                                };
                                if let Some(dur) = dur_us {
                                    self.next_timestamp_us = ts_us.saturating_add(dur as i64);
                                }
                                out.push(EncodedAudioPacket {
                                    chunk: EncodedAudioChunk {
                                        kind: EncodedChunkKind::Key,
                                        timestamp_us: ts_us,
                                        duration_us: dur_us,
                                        data: MediaBytes::from(payload),
                                    },
                                    decoder_config,
                                });
                            }
                        }
                    }
                    Err(err) if err.code() == MF_E_TRANSFORM_STREAM_CHANGE => {
                        if let Ok(info) = unsafe { self.transform.GetOutputStreamInfo(0) } {
                            self.min_output_bytes = info.cbSize;
                        }
                    }
                    Err(err) if err.code() == MF_E_TRANSFORM_NEED_MORE_INPUT => break,
                    Err(err) => return Err(text(err)),
                }
            }
            Ok(())
        }
    }

    impl AudioPacketEncoder for MfAudioPacketEncoder {
        fn encode(&mut self, audio: &DecodedAudioData) -> Result<Vec<EncodedAudioPacket>, String> {
            let interleaved = audio_config::to_interleaved_f32(audio);
            let pcm = audio_config::f32_to_pcm16_le(&interleaved);
            let len = u32::try_from(pcm.len())
                .map_err(|_| "pcm16 audio input exceeds u32 byte length".to_string())?;
            let (sample, buffer) = self.make_sample(len)?;
            // safety: copies pcm16 bytes into fresh mf sample with timestamps
            unsafe {
                let mut ptr = std::ptr::null_mut();
                buffer.Lock(&mut ptr, None, None).map_err(text)?;
                std::ptr::copy_nonoverlapping(pcm.as_ptr(), ptr, pcm.len());
                buffer.Unlock().map_err(text)?;
                buffer.SetCurrentLength(len).map_err(text)?;
                let _ = sample.SetSampleTime(audio.timestamp_us.saturating_mul(10));
                let _ = sample
                    .SetSampleDuration((audio.duration_us.min(i64::MAX as u64 / 10) as i64) * 10);
            }
            let mut out = Vec::new();
            // safety: submits pcm16 sample to mf audio encoder; drains first if queue full
            let first = unsafe { self.transform.ProcessInput(0, &sample, 0) };
            match first {
                Ok(()) => {}
                Err(err) if err.code() == MF_E_NOTACCEPTING => {
                    self.drain_output(Some(audio.timestamp_us), &mut out)?;
                    unsafe {
                        self.transform.ProcessInput(0, &sample, 0).map_err(text)?;
                    }
                }
                Err(err) => return Err(text(err)),
            }
            self.drain_output(Some(audio.timestamp_us), &mut out)?;
            Ok(out)
        }

        fn flush(&mut self) -> Result<Vec<EncodedAudioPacket>, String> {
            let mut out = Vec::new();
            // safety: drains buffered audio frames then flushes transform for subsequent stream
            unsafe {
                let _ = self.transform.ProcessMessage(MFT_MESSAGE_COMMAND_DRAIN, 0);
            }
            self.drain_output(None, &mut out)?;
            unsafe {
                let _ = self.transform.ProcessMessage(MFT_MESSAGE_COMMAND_FLUSH, 0);
                let _ = self
                    .transform
                    .ProcessMessage(MFT_MESSAGE_NOTIFY_START_OF_STREAM, 0);
            }
            Ok(out)
        }

        fn reset(&mut self) -> Result<(), String> {
            self.emitted_config = false;
            self.next_timestamp_us = 0;
            // safety: flushes audio encoder state on owning worker thread
            unsafe {
                let _ = self.transform.ProcessMessage(MFT_MESSAGE_COMMAND_FLUSH, 0);
                let _ = self
                    .transform
                    .ProcessMessage(MFT_MESSAGE_NOTIFY_START_OF_STREAM, 0);
            }
            Ok(())
        }

        fn reconfigure_bitrate(&mut self, bitrate: u64) -> Result<bool, String> {
            let clamped = bitrate.clamp(1, u32::MAX as u64) as u32;
            // safety: attempts dynamic audio bitrate update via ICodecAPI; falls back to worker drain+reopen
            unsafe {
                let Ok(codec_api) = self.transform.cast::<ICodecAPI>() else {
                    return Ok(false);
                };
                let value = VARIANT {
                    Anonymous: VARIANT_0 {
                        Anonymous: ManuallyDrop::new(VARIANT_0_0 {
                            vt: VT_UI4,
                            wReserved1: 0,
                            wReserved2: 0,
                            wReserved3: 0,
                            Anonymous: VARIANT_0_0_0 { ulVal: clamped },
                        }),
                    },
                };
                Ok(codec_api
                    .SetValue(&CODECAPI_AVEncCommonMeanBitRate, &value)
                    .is_ok())
            }
        }
    }

    const VIDEO: u32 = MF_SOURCE_READER_FIRST_VIDEO_STREAM.0 as u32;
    const AUDIO: u32 = MF_SOURCE_READER_FIRST_AUDIO_STREAM.0 as u32;
    // media foundation keeps time in units of 100 nanoseconds
    const TICKS: f64 = 10_000_000.0;
    // a frame whose time is this close to a seek target counts as at it
    const NEAR: f64 = 0.0005;
    // short forward seeks step from the current stream cursor instead of flushing the codec
    const FORWARD_STEP: f64 = 0.5;

    struct Stream {
        reader: IMFSourceReader,
        info: MediaInfo,
        // the decoded buffer's size and row stride, and the part of it that is picture
        coded: (u32, u32),
        stride: i32,
        picture: Area,
        // set when the decoder hands frames over as gpu surfaces
        gpu: Option<&'static Gpu>,
        converter: Option<Converter>,
        // set on software nv12 streams to unpack directly with gpu-matching chroma siting
        cpu_unpack: Option<CpuUnpack>,
        // the first frame, decoded while open checked that the gpu path works
        pending: Option<VideoFrame>,
        frame_duration: Option<f64>,
        // seconds the mp4 edit list moves pictures by
        shift: f64,
    }

    pub(super) struct Reader {
        stream: Stream,
        // source kept while opened in software during cold gpu warmup, for a seamless switch
        upgrade: Option<MediaSource>,
        // presentation time of the last delivered frame, so mid-stream gpu upgrade resumes after it
        last_time: Option<f64>,
        // true before any frame has been pulled, while the reader still sits at the start
        at_start: bool,
        // declared last so the reader is released before the apartment closes
        _apartment: Apartment,
    }

    // SAFETY: the engine opens, reads and drops a reader on one decode thread, the apartment
    // open joined
    unsafe impl Send for Reader {}

    // one d3d11 device that every hardware decoder in the process shares through the device
    // manager, as browsers do, so each video costs no device of its own
    pub(super) struct Gpu {
        device: ID3D11Device,
        context: ID3D11DeviceContext,
        video: ID3D11VideoDevice,
        playback: ID3D11VideoContext1,
        manager: IMFDXGIDeviceManager,
        multithread: ID3D11Multithread,
        shaders: OnceLock<Result<(ID3D11VertexShader, ID3D11PixelShader), String>>,
        unpacking: OnceLock<Result<Unpacking, String>>,
    }

    // the shaders that turn nv12 into rgb, and the sampler they read chroma through
    type Unpacking = (ID3D11VertexShader, ID3D11PixelShader, ID3D11SamplerState);

    // SAFETY: d3d11 devices are free threaded, the immediate context is multithread protected
    // before it is shared, and the device manager serializes its own callers
    unsafe impl Send for Gpu {}
    unsafe impl Sync for Gpu {}

    static GPU: OnceLock<Option<Gpu>> = OnceLock::new();
    static GPU_WARMUP: Once = Once::new();

    pub(super) fn gpu() -> Option<&'static Gpu> {
        // SAFETY: the out pointers refer to live locals for each call
        GPU.get_or_init(|| unsafe { Gpu::new() }).as_ref()
    }

    // starts d3d11, media foundation, and unpack shader initialization off the caller thread
    pub(super) fn warm_gpu() {
        if GPU.get().is_some() {
            return;
        }
        GPU_WARMUP.call_once(|| {
            let _ = std::thread::Builder::new()
                .name("ceri-video-gpu".into())
                .spawn(|| {
                    let _apartment = apartment();
                    let _ = mfreadwrite();
                    if let Some(gpu) = gpu() {
                        // safety: device is live for the process lifetime and shader compilation is
                        // synchronized by the unpacking oncelock
                        let _ = unsafe { gpu.unpacking_pipeline() };
                    }
                });
        });
    }

    impl Gpu {
        unsafe fn new() -> Option<Self> {
            let create_device = d3d11_create_device()?;
            let mf = mfplat().ok()?;
            unsafe {
                let mut raw_device: *mut c_void = std::ptr::null_mut();
                let mut raw_context: *mut c_void = std::ptr::null_mut();
                create_device(
                    std::ptr::null_mut(),
                    D3D_DRIVER_TYPE_HARDWARE,
                    HMODULE::default(),
                    D3D11_CREATE_DEVICE_VIDEO_SUPPORT | D3D11_CREATE_DEVICE_BGRA_SUPPORT,
                    std::ptr::null(),
                    0,
                    D3D11_SDK_VERSION,
                    &mut raw_device,
                    std::ptr::null_mut(),
                    &mut raw_context,
                )
                .ok()
                .ok()?;
                if raw_device.is_null() || raw_context.is_null() {
                    return None;
                }
                let device = ID3D11Device::from_raw(raw_device);
                let context = ID3D11DeviceContext::from_raw(raw_context);
                let multithread = context.cast::<ID3D11Multithread>().ok()?;
                let _ = multithread.SetMultithreadProtected(true);
                let mut token = 0;
                let mut raw_manager: *mut c_void = std::ptr::null_mut();
                (mf.create_dxgi_manager)(&mut token, &mut raw_manager)
                    .ok()
                    .ok()?;
                let manager = (!raw_manager.is_null())
                    .then(|| IMFDXGIDeviceManager::from_raw(raw_manager))?;
                manager.ResetDevice(&device, token).ok()?;
                Some(Self {
                    video: device.cast().ok()?,
                    playback: context.cast().ok()?,
                    device,
                    context,
                    manager,
                    multithread,
                    shaders: OnceLock::new(),
                    unpacking: OnceLock::new(),
                })
            }
        }

        unsafe fn texture(
            &self,
            (width, height): (u32, u32),
            format: DXGI_FORMAT,
            usage: D3D11_USAGE,
            bind: u32,
            access: u32,
            misc: u32,
        ) -> Result<ID3D11Texture2D, String> {
            let description = D3D11_TEXTURE2D_DESC {
                Width: width,
                Height: height,
                MipLevels: 1,
                ArraySize: 1,
                Format: format,
                SampleDesc: DXGI_SAMPLE_DESC {
                    Count: 1,
                    Quality: 0,
                },
                Usage: usage,
                BindFlags: bind,
                CPUAccessFlags: access,
                MiscFlags: misc,
            };
            let mut texture = None;
            unsafe {
                self.device
                    .CreateTexture2D(&description, None, Some(&mut texture))
                    .map_err(text)?;
            }
            texture.ok_or_else(|| "Direct3D returned no texture".to_string())
        }

        // a processor drawing the shown part of coded sized frames in the input colour space
        // over a whole picture in sdr
        unsafe fn processor(
            &self,
            coded: (u32, u32),
            shown: Area,
            input: DXGI_COLOR_SPACE_TYPE,
        ) -> Result<(ID3D11VideoProcessorEnumerator, ID3D11VideoProcessor), String> {
            unsafe {
                let content = D3D11_VIDEO_PROCESSOR_CONTENT_DESC {
                    InputFrameFormat: D3D11_VIDEO_FRAME_FORMAT_PROGRESSIVE,
                    InputWidth: coded.0,
                    InputHeight: coded.1,
                    OutputWidth: shown.width,
                    OutputHeight: shown.height,
                    Usage: D3D11_VIDEO_USAGE_PLAYBACK_NORMAL,
                    ..Default::default()
                };
                let enumerator = self
                    .video
                    .CreateVideoProcessorEnumerator(&content)
                    .map_err(text)?;
                let processor = self
                    .video
                    .CreateVideoProcessor(&enumerator, 0)
                    .map_err(text)?;
                let source = RECT {
                    left: shown.left as i32,
                    top: shown.top as i32,
                    right: (shown.left + shown.width) as i32,
                    bottom: (shown.top + shown.height) as i32,
                };
                let whole = RECT {
                    left: 0,
                    top: 0,
                    right: shown.width as i32,
                    bottom: shown.height as i32,
                };
                let playback = &self.playback;
                playback.VideoProcessorSetStreamFrameFormat(
                    &processor,
                    0,
                    D3D11_VIDEO_FRAME_FORMAT_PROGRESSIVE,
                );
                playback.VideoProcessorSetStreamSourceRect(&processor, 0, true, Some(&source));
                playback.VideoProcessorSetStreamDestRect(&processor, 0, true, Some(&whole));
                playback.VideoProcessorSetOutputTargetRect(&processor, true, Some(&whole));
                // drivers would otherwise sharpen or denoise, which the software path never does
                playback.VideoProcessorSetStreamAutoProcessingMode(&processor, 0, false);
                playback.VideoProcessorSetStreamColorSpace1(&processor, 0, input);
                playback.VideoProcessorSetOutputColorSpace1(&processor, SDR);
                Ok((enumerator, processor))
            }
        }

        unsafe fn output_view(
            &self,
            texture: &ID3D11Texture2D,
            enumerator: &ID3D11VideoProcessorEnumerator,
        ) -> Result<ID3D11VideoProcessorOutputView, String> {
            let described = D3D11_VIDEO_PROCESSOR_OUTPUT_VIEW_DESC {
                ViewDimension: D3D11_VPOV_DIMENSION_TEXTURE2D,
                Anonymous: D3D11_VIDEO_PROCESSOR_OUTPUT_VIEW_DESC_0 {
                    Texture2D: D3D11_TEX2D_VPOV { MipSlice: 0 },
                },
            };
            let mut view = None;
            unsafe {
                self.video
                    .CreateVideoProcessorOutputView(
                        texture,
                        enumerator,
                        &described,
                        Some(&mut view),
                    )
                    .map_err(text)?;
            }
            view.ok_or_else(|| "Direct3D returned no output view".to_string())
        }

        // a slice of the input texture drawn over the output view's picture
        unsafe fn blt(
            &self,
            (enumerator, processor): (&ID3D11VideoProcessorEnumerator, &ID3D11VideoProcessor),
            input: &ID3D11Texture2D,
            slice: u32,
            output: &ID3D11VideoProcessorOutputView,
        ) -> Result<(), String> {
            let described = D3D11_VIDEO_PROCESSOR_INPUT_VIEW_DESC {
                FourCC: 0,
                ViewDimension: D3D11_VPIV_DIMENSION_TEXTURE2D,
                Anonymous: D3D11_VIDEO_PROCESSOR_INPUT_VIEW_DESC_0 {
                    Texture2D: D3D11_TEX2D_VPIV {
                        MipSlice: 0,
                        ArraySlice: slice,
                    },
                },
            };
            let mut view = None;
            unsafe {
                self.video
                    .CreateVideoProcessorInputView(input, enumerator, &described, Some(&mut view))
                    .map_err(text)?;
                let stream = D3D11_VIDEO_PROCESSOR_STREAM {
                    Enable: true.into(),
                    pInputSurface: ManuallyDrop::new(view),
                    ..Default::default()
                };
                let blitted = self.playback.VideoProcessorBlt(
                    processor,
                    output,
                    0,
                    std::slice::from_ref(&stream),
                );
                drop(ManuallyDrop::into_inner(stream.pInputSurface));
                blitted.map_err(text)
            }
        }

        unsafe fn constants(&self, values: &[[f32; 4]]) -> Result<ID3D11Buffer, String> {
            let described = D3D11_BUFFER_DESC {
                ByteWidth: size_of_val(values) as u32,
                Usage: D3D11_USAGE_IMMUTABLE,
                BindFlags: D3D11_BIND_CONSTANT_BUFFER.0 as u32,
                ..Default::default()
            };
            let data = D3D11_SUBRESOURCE_DATA {
                pSysMem: values.as_ptr().cast(),
                ..Default::default()
            };
            let mut buffer = None;
            unsafe {
                self.device
                    .CreateBuffer(&described, Some(&data), Some(&mut buffer))
                    .map_err(text)?;
            }
            buffer.ok_or_else(|| "Direct3D returned no buffer".to_string())
        }

        unsafe fn unpacking_pipeline(&self) -> Result<&Unpacking, String> {
            self.unpacking
                .get_or_init(|| unsafe {
                    let (vertices, pixels) = shaders(&self.device, UNPACK)?;
                    let described = D3D11_SAMPLER_DESC {
                        Filter: D3D11_FILTER_MIN_MAG_LINEAR_MIP_POINT,
                        AddressU: D3D11_TEXTURE_ADDRESS_CLAMP,
                        AddressV: D3D11_TEXTURE_ADDRESS_CLAMP,
                        AddressW: D3D11_TEXTURE_ADDRESS_CLAMP,
                        ComparisonFunc: D3D11_COMPARISON_NEVER,
                        MaxLOD: f32::MAX,
                        ..Default::default()
                    };
                    let mut sampler = None;
                    self.device
                        .CreateSamplerState(&described, Some(&mut sampler))
                        .map_err(text)?;
                    let sampler = sampler.ok_or("Direct3D returned no sampler")?;
                    Ok((vertices, pixels, sampler))
                })
                .as_ref()
                .map_err(Clone::clone)
        }

        // an nv12 texture this device can read drawn into a bgra one through the rows
        unsafe fn unpack(
            &self,
            rows: &ID3D11Buffer,
            source: &ID3D11Texture2D,
            target: &ID3D11Texture2D,
            (width, height): (u32, u32),
        ) -> Result<(), String> {
            let (vertices, pixels, between) = unsafe { self.unpacking_pipeline()? };
            // the planes of an nv12 texture are read as one and two channel textures
            let plane = |format| {
                let described = D3D11_SHADER_RESOURCE_VIEW_DESC {
                    Format: format,
                    ViewDimension: D3D11_SRV_DIMENSION_TEXTURE2D,
                    Anonymous: D3D11_SHADER_RESOURCE_VIEW_DESC_0 {
                        Texture2D: D3D11_TEX2D_SRV {
                            MostDetailedMip: 0,
                            MipLevels: 1,
                        },
                    },
                };
                let mut view = None;
                unsafe {
                    self.device
                        .CreateShaderResourceView(source, Some(&described), Some(&mut view))
                        .map_err(text)?;
                }
                view.ok_or_else(|| "Direct3D returned no view".to_string())
            };
            let planes = [
                Some(plane(DXGI_FORMAT_R8_UNORM)?),
                Some(plane(DXGI_FORMAT_R8G8_UNORM)?),
            ];
            let mut drawn = None;
            unsafe {
                self.device
                    .CreateRenderTargetView(target, None, Some(&mut drawn))
                    .map_err(text)?;
                let context = &self.context;
                // decoders on other threads share the context, so the draw's state is held whole
                self.multithread.Enter();
                context.IASetPrimitiveTopology(D3D_PRIMITIVE_TOPOLOGY_TRIANGLELIST);
                context.IASetInputLayout(None);
                context.VSSetShader(vertices, None);
                context.PSSetShader(pixels, None);
                context.PSSetConstantBuffers(0, Some(&[Some(rows.clone())]));
                context.PSSetShaderResources(0, Some(&planes));
                context.PSSetSamplers(0, Some(&[Some(between.clone())]));
                context.OMSetRenderTargets(Some(&[drawn]), None);
                context.RSSetViewports(Some(&[D3D11_VIEWPORT {
                    Width: width as f32,
                    Height: height as f32,
                    MaxDepth: 1.0,
                    ..Default::default()
                }]));
                context.Draw(3, 0);
                context.PSSetShaderResources(0, Some(&[None, None]));
                context.OMSetRenderTargets(None, None);
                self.multithread.Leave();
            }
            Ok(())
        }

        // an hdr10 texture drawn into an sdr one through the curve, as chromium tone maps
        unsafe fn tone(
            &self,
            curve: &ID3D11Buffer,
            source: &ID3D11Texture2D,
            target: &ID3D11Texture2D,
            (width, height): (u32, u32),
        ) -> Result<(), String> {
            let (vertices, pixels) = self
                .shaders
                .get_or_init(|| unsafe { shaders(&self.device, TONE_MAP) })
                .as_ref()
                .map_err(Clone::clone)?;
            let (mut read, mut drawn) = (None, None);
            unsafe {
                self.device
                    .CreateShaderResourceView(source, None, Some(&mut read))
                    .map_err(text)?;
                self.device
                    .CreateRenderTargetView(target, None, Some(&mut drawn))
                    .map_err(text)?;
                let context = &self.context;
                // decoders on other threads share the context, so the draw's state is held whole
                self.multithread.Enter();
                context.IASetPrimitiveTopology(D3D_PRIMITIVE_TOPOLOGY_TRIANGLELIST);
                context.IASetInputLayout(None);
                context.VSSetShader(vertices, None);
                context.PSSetShader(pixels, None);
                context.PSSetConstantBuffers(0, Some(&[Some(curve.clone())]));
                context.PSSetShaderResources(0, Some(&[read]));
                context.OMSetRenderTargets(Some(&[drawn]), None);
                context.RSSetViewports(Some(&[D3D11_VIEWPORT {
                    Width: width as f32,
                    Height: height as f32,
                    MaxDepth: 1.0,
                    ..Default::default()
                }]));
                context.Draw(3, 0);
                context.PSSetShaderResources(0, Some(&[None]));
                context.OMSetRenderTargets(None, None);
                self.multithread.Leave();
            }
            Ok(())
        }
    }

    // pq in bt.2020 to linear light with 203 nits as 1, the curve's gain on the brightest
    // channel, then bt.709 primaries and the srgb curve
    const TONE_MAP: &str = r"
cbuffer Curve : register(b0) {
    float4 points[8];
    float4 count;
};
Texture2D<float4> source : register(t0);

float4 vertices(uint id : SV_VertexID) : SV_Position {
    float2 at = float2((id << 1) & 2, id & 2);
    return float4(at * float2(2, -2) + float2(-1, 1), 0, 1);
}

float gain(float x) {
    int last = (int)count.x - 1;
    if (x <= points[0].x) return points[0].y;
    if (x >= points[last].x) return points[last].y + log2(points[last].x / x);
    int i = 0;
    [unroll] for (int j = 1; j < 7; j++) if (j < last && x >= points[j].x) i = j;
    float4 a = points[i];
    float4 b = points[i + 1];
    float h = b.x - a.x;
    float ma = a.z * h;
    float mb = b.z * h;
    float t = (x - a.x) / h;
    float c3 = 2 * a.y + ma - 2 * b.y + mb;
    float c2 = -3 * a.y + 3 * b.y - 2 * ma - mb;
    return ((c3 * t + c2) * t + ma) * t + a.y;
}

float4 pixels(float4 at : SV_Position) : SV_Target {
    float3 e = pow(saturate(source.Load(int3(at.xy, 0)).rgb), 1 / 78.84375);
    float3 c = pow(max(e - 0.8359375, 0) / (18.8515625 - 18.6875 * e), 1 / 0.1593017578125);
    c *= 10000.0 / 203.0;
    if (count.x > 0) c *= exp2(gain(max(max(c.r, c.g), c.b)));
    c = saturate(mul(float3x3(
        1.660491, -0.587641, -0.072850,
        -0.124550, 1.132900, -0.008349,
        -0.018151, -0.100579, 1.118730), c));
    c = c <= 0.0031308 ? 12.92 * c : 1.055 * pow(c, 1 / 2.4) - 0.055;
    return float4(c, 1);
}
";

    // an 8 bit nv12 surface to rgb: luma as it is, chroma read between its samples as if
    // each sat in the middle of its four luma samples, which is how chromium draws video;
    // the driver's video processor sets chroma a luma row higher
    const UNPACK: &str = r"
cbuffer Matrix : register(b0) {
    float4 red;
    float4 green;
    float4 blue;
    float4 frame;
};
Texture2D<float> luma : register(t0);
Texture2D<float2> chroma : register(t1);
SamplerState between : register(s0);

float4 vertices(uint id : SV_VertexID) : SV_Position {
    float2 at = float2((id << 1) & 2, id & 2);
    return float4(at * float2(2, -2) + float2(-1, 1), 0, 1);
}

float4 pixels(float4 at : SV_Position) : SV_Target {
    float2 spot = at.xy + frame.xy;
    float3 yuv = float3(luma.Load(int3(spot, 0)), chroma.SampleLevel(between, spot / frame.zw, 0));
    return float4(saturate(float3(
        dot(red.xyz, yuv) + red.w,
        dot(green.xyz, yuv) + green.w,
        dot(blue.xyz, yuv) + blue.w)), 1);
}
";

    fn video_color_space(space: DXGI_COLOR_SPACE_TYPE) -> Option<VideoColorSpace> {
        match space {
            DXGI_COLOR_SPACE_YCBCR_STUDIO_G22_LEFT_P601 => Some(VideoColorSpace::Bt601Limited),
            DXGI_COLOR_SPACE_YCBCR_FULL_G22_LEFT_P601 => Some(VideoColorSpace::Bt601Full),
            DXGI_COLOR_SPACE_YCBCR_STUDIO_G22_LEFT_P709 => Some(VideoColorSpace::Bt709Limited),
            DXGI_COLOR_SPACE_YCBCR_FULL_G22_LEFT_P709 => Some(VideoColorSpace::Bt709Full),
            DXGI_COLOR_SPACE_YCBCR_STUDIO_G22_LEFT_P2020 => Some(VideoColorSpace::Bt2020Limited),
            DXGI_COLOR_SPACE_YCBCR_FULL_G22_LEFT_P2020 => Some(VideoColorSpace::Bt2020Full),
            _ => None,
        }
    }

    // the rows that take y, u and v as the surface holds them to r, g and b for the 8 bit
    // colour spaces the shader draws, then the shown part's corner and the surface's size
    pub(super) fn unpacking_rows(
        space: DXGI_COLOR_SPACE_TYPE,
        shown: Area,
        surface: (u32, u32),
    ) -> Option<[[f32; 4]; 4]> {
        let (kr, kb, studio) = match space {
            DXGI_COLOR_SPACE_YCBCR_STUDIO_G22_LEFT_P709 => (0.2126, 0.0722, true),
            DXGI_COLOR_SPACE_YCBCR_FULL_G22_LEFT_P709 => (0.2126, 0.0722, false),
            DXGI_COLOR_SPACE_YCBCR_STUDIO_G22_LEFT_P601 => (0.299, 0.114, true),
            DXGI_COLOR_SPACE_YCBCR_FULL_G22_LEFT_P601 => (0.299, 0.114, false),
            DXGI_COLOR_SPACE_YCBCR_STUDIO_G22_LEFT_P2020 => (0.2627, 0.0593, true),
            DXGI_COLOR_SPACE_YCBCR_FULL_G22_LEFT_P2020 => (0.2627, 0.0593, false),
            _ => return None,
        };
        Some(ycbcr_rows(kr, kb, studio, shown, surface))
    }

    unsafe fn shaders(
        device: &ID3D11Device,
        source: &str,
    ) -> Result<(ID3D11VertexShader, ID3D11PixelShader), String> {
        let compile = d3d_compile()?;
        let compiled = |entry: PCSTR, target: PCSTR| {
            let mut raw_code: *mut c_void = std::ptr::null_mut();
            let mut raw_errors: *mut c_void = std::ptr::null_mut();
            let compiled = unsafe {
                compile(
                    source.as_ptr().cast(),
                    source.len(),
                    PCSTR::null(),
                    std::ptr::null(),
                    std::ptr::null_mut(),
                    entry,
                    target,
                    0,
                    0,
                    &mut raw_code,
                    &mut raw_errors,
                )
                .ok()
            };
            // safety: non-null out pointers own freshly allocated COM blobs even on error
            let code = (!raw_code.is_null()).then(|| unsafe { ID3DBlob::from_raw(raw_code) });
            let errors = (!raw_errors.is_null()).then(|| unsafe { ID3DBlob::from_raw(raw_errors) });
            let bytes = |blob: &ID3DBlob| unsafe {
                std::slice::from_raw_parts(
                    blob.GetBufferPointer().cast::<u8>(),
                    blob.GetBufferSize(),
                )
                .to_vec()
            };
            match (compiled, code) {
                (Ok(()), Some(code)) => Ok(bytes(&code)),
                (compiled, _) => Err(errors.as_ref().map_or_else(
                    || compiled.err().map(text).unwrap_or_default(),
                    |errors| String::from_utf8_lossy(&bytes(errors)).into_owned(),
                )),
            }
        };
        let (mut vertices, mut pixels) = (None, None);
        unsafe {
            device
                .CreateVertexShader(
                    &compiled(s!("vertices"), s!("vs_4_0"))?,
                    None,
                    Some(&mut vertices),
                )
                .map_err(text)?;
            device
                .CreatePixelShader(
                    &compiled(s!("pixels"), s!("ps_4_0"))?,
                    None,
                    Some(&mut pixels),
                )
                .map_err(text)?;
        }
        vertices
            .zip(pixels)
            .ok_or_else(|| "Direct3D returned no shader".to_string())
    }

    const SDR: DXGI_COLOR_SPACE_TYPE = DXGI_COLOR_SPACE_RGB_FULL_G22_NONE_P709;
    const HDR10: DXGI_COLOR_SPACE_TYPE = DXGI_COLOR_SPACE_RGB_FULL_G2084_NONE_P2020;

    // turns the decoder's nv12 or p010 surfaces into bgra pictures on the gpu, or into hdr10
    // ones for an hdr source while the presenter shows it on a display in hdr
    struct Converter {
        enumerator: ID3D11VideoProcessorEnumerator,
        processor: ID3D11VideoProcessor,
        // pictures the engine or presenter may still hold; one only the pool holds is free
        pictures: Vec<Arc<Picture>>,
        readback: Arc<Mutex<Readback>>,
        size: (u32, u32),
        // for an hdr source the processor gives hdr10, which this tone map takes to sdr
        curve: Option<ID3D11Buffer>,
        staged: Option<(ID3D11Texture2D, ID3D11VideoProcessorOutputView)>,
        // what the presenter last asked for, and what the pool's pictures hold
        wanted: Arc<AtomicBool>,
        hdr10: bool,
        // for 8 bit sdr the surface is shared directly in nv12 for the presenter's
        // hlsl nv12 converter, falling back to decoder-side shader unpack when shared nv12 is refused
        unpacked: Option<(DXGI_COLOR_SPACE_TYPE, Area)>,
        direct_nv12: bool,
        readable: Option<(ID3D11Texture2D, ID3D11Buffer)>,
    }

    // a converted frame in a texture the presenter opens by its handle; the keyed mutex orders
    // the decoder's writes and reads against the presenter's copies
    struct Picture {
        gpu: &'static Gpu,
        texture: ID3D11Texture2D,
        view: Option<ID3D11VideoProcessorOutputView>,
        mutex: IDXGIKeyedMutex,
        handle: HANDLE,
        hdr10: bool,
        nv12: Option<(Nv12SurfaceInfo, CpuUnpack)>,
        curve: Option<ID3D11Buffer>,
        wanted: Arc<AtomicBool>,
        readback: Arc<Mutex<Readback>>,
        size: (u32, u32),
    }

    // what a converter's pictures take turns with to be read back, made when one is first
    // painted: a staging texture, and for hdr10 pictures a target the tone map draws sdr into
    #[derive(Default)]
    struct Readback {
        staging: Option<ID3D11Texture2D>,
        nv12_staging: Option<((u32, u32), ID3D11Texture2D)>,
        toned: Option<ID3D11Texture2D>,
    }

    // SAFETY: d3d11 resources are free threaded, and the one context they meet is multithread
    // protected
    unsafe impl Send for Picture {}
    unsafe impl Sync for Picture {}

    impl Drop for Picture {
        fn drop(&mut self) {
            // SAFETY: the handle came from CreateSharedHandle and is closed only here
            let _ = unsafe { CloseHandle(self.handle) };
        }
    }

    impl VideoSurface for Picture {
        fn shared_handle(&self) -> isize {
            self.handle.0 as isize
        }

        fn read(&self) -> Result<Vec<u8>, String> {
            let mut kept = self.readback.lock().unwrap_or_else(PoisonError::into_inner);
            let Readback {
                staging,
                nv12_staging,
                toned,
            } = &mut *kept;
            let context = &self.gpu.context;
            // safety: staging textures match the picture dimensions and format, keyed mutex
            // serializes copies on key 0, and mapped reads stay within row pitch bounds
            unsafe {
                if let Some((nv12, cpu_unpack)) = self.nv12 {
                    let needs_alloc = nv12_staging
                        .as_ref()
                        .is_none_or(|(coded, _)| *coded != nv12.coded);
                    if needs_alloc {
                        let tex = self.gpu.texture(
                            nv12.coded,
                            DXGI_FORMAT_NV12,
                            D3D11_USAGE_STAGING,
                            0,
                            D3D11_CPU_ACCESS_READ.0 as u32,
                            0,
                        )?;
                        *nv12_staging = Some((nv12.coded, tex));
                    }
                    let (_, nv12_stage) = nv12_staging.as_ref().expect("nv12 staging allocated");
                    self.mutex.AcquireSync(0, INFINITE).map_err(text)?;
                    context.CopyResource(nv12_stage, &self.texture);
                    self.mutex.ReleaseSync(0).map_err(text)?;
                    let mut mapped = D3D11_MAPPED_SUBRESOURCE::default();
                    context
                        .Map(nv12_stage, 0, D3D11_MAP_READ, 0, Some(&mut mapped))
                        .map_err(text)?;
                    let pitch = mapped.RowPitch as usize;
                    let y_len = pitch * nv12.coded.1 as usize;
                    let uv_len = pitch * (nv12.coded.1 as usize / 2);
                    let base = mapped.pData.cast::<u8>();
                    let y_plane = std::slice::from_raw_parts(base, y_len);
                    let uv_plane = std::slice::from_raw_parts(base.add(y_len), uv_len);
                    let picture = Area {
                        left: nv12.crop[0],
                        top: nv12.crop[1],
                        width: nv12.crop[2],
                        height: nv12.crop[3],
                    };
                    let bgra =
                        unpack_nv12(y_plane, uv_plane, pitch, nv12.coded, picture, cpu_unpack);
                    context.Unmap(nv12_stage, 0);
                    return bgra;
                }
                let staging = match staging {
                    Some(made) => made,
                    None => staging.insert(self.gpu.texture(
                        self.size,
                        DXGI_FORMAT_B8G8R8A8_UNORM,
                        D3D11_USAGE_STAGING,
                        0,
                        D3D11_CPU_ACCESS_READ.0 as u32,
                        0,
                    )?),
                };
                let toned = match (self.curve.as_ref().filter(|_| self.hdr10), toned) {
                    (Some(curve), Some(made)) => Some((curve, &*made)),
                    (Some(curve), toned) => Some((
                        curve,
                        &*toned.insert(self.gpu.texture(
                            self.size,
                            DXGI_FORMAT_B8G8R8A8_UNORM,
                            D3D11_USAGE_DEFAULT,
                            D3D11_BIND_RENDER_TARGET.0 as u32,
                            0,
                            0,
                        )?),
                    )),
                    (None, _) => None,
                };
                self.mutex.AcquireSync(0, INFINITE).map_err(text)?;
                let copied = match toned {
                    Some((curve, toned)) => self
                        .gpu
                        .tone(curve, &self.texture, toned, self.size)
                        .map(|()| context.CopyResource(&*staging, toned)),
                    None => {
                        context.CopyResource(&*staging, &self.texture);
                        Ok(())
                    }
                };
                self.mutex.ReleaseSync(0).map_err(text)?;
                copied?;
                let mut mapped = D3D11_MAPPED_SUBRESOURCE::default();
                context
                    .Map(&*staging, 0, D3D11_MAP_READ, 0, Some(&mut mapped))
                    .map_err(text)?;
                let row = self.size.0 as usize * 4;
                let mut bgra = Vec::with_capacity(row * self.size.1 as usize);
                for y in 0..self.size.1 as usize {
                    let start = mapped.pData.cast::<u8>().add(y * mapped.RowPitch as usize);
                    bgra.extend_from_slice(std::slice::from_raw_parts(start, row));
                }
                context.Unmap(&*staging, 0);
                Ok(bgra)
            }
        }

        fn hdr10(&self) -> bool {
            self.hdr10
        }

        fn nv12_info(&self) -> Option<Nv12SurfaceInfo> {
            self.nv12.map(|(info, _)| info)
        }

        fn show_hdr(&self, display: bool) {
            self.wanted.store(display, Ordering::Relaxed);
        }
    }

    impl Converter {
        unsafe fn new(
            gpu: &Gpu,
            kind: &IMFMediaType,
            native: Option<&IMFMediaType>,
            picture: Area,
            coded: (u32, u32),
        ) -> Result<Self, String> {
            unsafe {
                let input = color_space(kind, native, picture.height);
                let (enumerator, processor) = gpu.processor(coded, picture, input)?;
                let decoded = match kind.GetGUID(&MF_MT_SUBTYPE) {
                    Ok(subtype) if subtype == MFVideoFormat_P010 => DXGI_FORMAT_P010,
                    _ => DXGI_FORMAT_NV12,
                };
                let hdr_source = [
                    DXGI_COLOR_SPACE_YCBCR_STUDIO_G2084_LEFT_P2020,
                    DXGI_COLOR_SPACE_YCBCR_STUDIO_GHLG_TOPLEFT_P2020,
                ]
                .contains(&input)
                    && enumerator
                        .cast::<ID3D11VideoProcessorEnumerator1>()
                        .and_then(|enumerator| {
                            enumerator.CheckVideoProcessorFormatConversion(
                                decoded,
                                input,
                                DXGI_FORMAT_R10G10B10A2_UNORM,
                                HDR10,
                            )
                        })
                        .is_ok_and(|supported| supported.as_bool());
                let curve = match hdr_source {
                    true => {
                        let peak = [&MF_MT_MAX_LUMINANCE_LEVEL, &MF_MT_MAX_MASTERING_LUMINANCE]
                            .into_iter()
                            .flat_map(|key| {
                                [Some(kind), native]
                                    .into_iter()
                                    .flatten()
                                    .map(move |kind| kind.GetUINT32(key))
                            })
                            .find_map(|value| value.ok().filter(|&nits| nits > 0))
                            .map_or(1000.0, |nits| nits as f32);
                        gpu.playback
                            .VideoProcessorSetOutputColorSpace1(&processor, HDR10);
                        Some(gpu.constants(&sdr_curve(peak))?)
                    }
                    false => None,
                };
                let unpacked = (decoded == DXGI_FORMAT_NV12
                    && unpacking_rows(input, picture, coded).is_some()
                    && video_color_space(input).is_some())
                .then_some((input, picture));
                Ok(Self {
                    enumerator,
                    processor,
                    pictures: Vec::new(),
                    readback: Arc::default(),
                    size: (picture.width, picture.height),
                    curve,
                    staged: None,
                    wanted: Arc::default(),
                    hdr10: false,
                    direct_nv12: unpacked.is_some(),
                    unpacked,
                    readable: None,
                })
            }
        }

        unsafe fn nv12_picture(
            &mut self,
            gpu: &'static Gpu,
            coded: (u32, u32),
            space: DXGI_COLOR_SPACE_TYPE,
            shown: Area,
        ) -> Result<Arc<Picture>, String> {
            let color_space = video_color_space(space)
                .ok_or_else(|| "unsupported nv12 colour space".to_string())?;
            let crop = [shown.left, shown.top, shown.width, shown.height];
            if let Some(free) = self.pictures.iter().find(|picture| {
                Arc::strong_count(picture) == 1
                    && picture.nv12.is_some_and(|(info, _)| {
                        info.coded == coded && info.crop == crop && info.color_space == color_space
                    })
            }) {
                return Ok(free.clone());
            }
            let rows = unpacking_rows(space, shown, coded)
                .ok_or_else(|| "the colour space has no rows".to_string())?;
            let info = Nv12SurfaceInfo {
                coded,
                crop,
                color_space,
            };
            unsafe {
                let texture = gpu.texture(
                    coded,
                    DXGI_FORMAT_NV12,
                    D3D11_USAGE_DEFAULT,
                    SHADER_READ.0 as u32,
                    0,
                    (D3D11_RESOURCE_MISC_SHARED_KEYEDMUTEX.0
                        | D3D11_RESOURCE_MISC_SHARED_NTHANDLE.0) as u32,
                )?;
                let handle = texture
                    .cast::<IDXGIResource1>()
                    .and_then(|resource| {
                        resource.CreateSharedHandle(
                            None,
                            DXGI_SHARED_RESOURCE_READ.0 | DXGI_SHARED_RESOURCE_WRITE.0,
                            PCWSTR::null(),
                        )
                    })
                    .map_err(text)?;
                let picture = Arc::new(Picture {
                    gpu,
                    mutex: texture.cast().map_err(text)?,
                    texture,
                    view: None,
                    handle,
                    hdr10: false,
                    nv12: Some((info, CpuUnpack::from_rows(rows))),
                    curve: None,
                    wanted: self.wanted.clone(),
                    readback: self.readback.clone(),
                    size: self.size,
                });
                self.pictures.push(picture.clone());
                Ok(picture)
            }
        }

        unsafe fn picture(&mut self, gpu: &'static Gpu) -> Result<Arc<Picture>, String> {
            if let Some(free) = self
                .pictures
                .iter()
                .find(|picture| Arc::strong_count(picture) == 1 && picture.nv12.is_none())
            {
                return Ok(free.clone());
            }
            let format = if self.hdr10 {
                DXGI_FORMAT_R10G10B10A2_UNORM
            } else {
                DXGI_FORMAT_B8G8R8A8_UNORM
            };
            unsafe {
                let texture = gpu.texture(
                    self.size,
                    format,
                    D3D11_USAGE_DEFAULT,
                    (D3D11_BIND_RENDER_TARGET.0 | D3D11_BIND_SHADER_RESOURCE.0) as u32,
                    0,
                    (D3D11_RESOURCE_MISC_SHARED_KEYEDMUTEX.0
                        | D3D11_RESOURCE_MISC_SHARED_NTHANDLE.0) as u32,
                )?;
                let view = gpu.output_view(&texture, &self.enumerator)?;
                let handle = texture
                    .cast::<IDXGIResource1>()
                    .and_then(|resource| {
                        resource.CreateSharedHandle(
                            None,
                            DXGI_SHARED_RESOURCE_READ.0 | DXGI_SHARED_RESOURCE_WRITE.0,
                            PCWSTR::null(),
                        )
                    })
                    .map_err(text)?;
                let picture = Arc::new(Picture {
                    gpu,
                    mutex: texture.cast().map_err(text)?,
                    texture,
                    view: Some(view),
                    handle,
                    hdr10: self.hdr10,
                    nv12: None,
                    curve: self.curve.clone(),
                    wanted: self.wanted.clone(),
                    readback: self.readback.clone(),
                    size: self.size,
                });
                self.pictures.push(picture.clone());
                Ok(picture)
            }
        }

        // the sample's surface drawn into a free picture; a frame in system memory means no
        // gpu decoder
        unsafe fn convert(
            &mut self,
            gpu: &'static Gpu,
            sample: &IMFSample,
        ) -> Result<Arc<Picture>, String> {
            unsafe {
                let hdr10 = self.curve.is_some() && self.wanted.load(Ordering::Relaxed);
                if hdr10 != self.hdr10 {
                    // pictures still held keep their format, and the pool starts over
                    self.pictures.clear();
                    self.hdr10 = hdr10;
                }
                let surface: IMFDXGIBuffer = sample
                    .GetBufferByIndex(0)
                    .and_then(|buffer| buffer.cast())
                    .map_err(|_| "the decoder gave a frame outside the gpu".to_string())?;
                let mut texture: Option<ID3D11Texture2D> = None;
                surface
                    .GetResource(&ID3D11Texture2D::IID, (&raw mut texture).cast())
                    .map_err(text)?;
                let texture = texture.ok_or("the decoder gave no texture")?;
                let slice = surface.GetSubresourceIndex().map_err(text)?;
                if let Some((space, shown)) = self.unpacked {
                    let mut described = D3D11_TEXTURE2D_DESC::default();
                    texture.GetDesc(&mut described);
                    let coded = (described.Width, described.Height);
                    // share raw nv12 directly into the presenter's hlsl nv12 converter
                    if self.direct_nv12 {
                        match self.nv12_picture(gpu, coded, space, shown) {
                            Ok(picture) => {
                                picture.mutex.AcquireSync(0, INFINITE).map_err(text)?;
                                gpu.context.CopySubresourceRegion(
                                    &picture.texture,
                                    0,
                                    0,
                                    0,
                                    0,
                                    &texture,
                                    slice,
                                    None,
                                );
                                picture.mutex.ReleaseSync(0).map_err(text)?;
                                return Ok(picture);
                            }
                            Err(_) => {
                                self.direct_nv12 = false;
                            }
                        }
                    }
                    let picture = self.picture(gpu)?;
                    let (readable, rows) = match &mut self.readable {
                        Some(made) => made,
                        made => {
                            let rows = unpacking_rows(space, shown, coded)
                                .ok_or("the colour space has no rows")?;
                            let readable = gpu.texture(
                                coded,
                                DXGI_FORMAT_NV12,
                                D3D11_USAGE_DEFAULT,
                                SHADER_READ.0 as u32,
                                0,
                                0,
                            )?;
                            &*made.insert((readable, gpu.constants(&rows)?))
                        }
                    };
                    // a decoder's surface is one slice of an array only the decoder can bind
                    gpu.context
                        .CopySubresourceRegion(readable, 0, 0, 0, 0, &texture, slice, None);
                    picture.mutex.AcquireSync(0, INFINITE).map_err(text)?;
                    let drawn = gpu.unpack(rows, readable, &picture.texture, self.size);
                    let released = picture.mutex.ReleaseSync(0).map_err(text);
                    drawn.and(released)?;
                    return Ok(picture);
                }
                let picture = self.picture(gpu)?;
                let processing = (&self.enumerator, &self.processor);
                let Some(curve) = self.curve.as_ref().filter(|_| !hdr10) else {
                    let view = picture
                        .view
                        .as_ref()
                        .ok_or("missing video processor output view")?;
                    picture.mutex.AcquireSync(0, INFINITE).map_err(text)?;
                    let blitted = gpu.blt(processing, &texture, slice, view);
                    let released = picture.mutex.ReleaseSync(0).map_err(text);
                    blitted.and(released)?;
                    return Ok(picture);
                };
                // an hdr source on its way to sdr stops in hdr10 for the tone map
                let (staged, view) = match &mut self.staged {
                    Some(staged) => &*staged,
                    staged => {
                        let texture = gpu.texture(
                            self.size,
                            DXGI_FORMAT_R10G10B10A2_UNORM,
                            D3D11_USAGE_DEFAULT,
                            (D3D11_BIND_RENDER_TARGET.0 | D3D11_BIND_SHADER_RESOURCE.0) as u32,
                            0,
                            0,
                        )?;
                        let view = gpu.output_view(&texture, &self.enumerator)?;
                        &*staged.insert((texture, view))
                    }
                };
                gpu.blt(processing, &texture, slice, view)?;
                picture.mutex.AcquireSync(0, INFINITE).map_err(text)?;
                let toned = gpu.tone(curve, staged, &picture.texture, self.size);
                let released = picture.mutex.ReleaseSync(0).map_err(text);
                toned.and(released)?;
                Ok(picture)
            }
        }
    }

    // the decoder's matrix, range and transfer as a dxgi colour space, taken from the stream
    // where the decoder's output type leaves them out; with no matrix named, hd pictures count
    // as bt.709 and smaller ones as bt.601, as players commonly guess
    unsafe fn color_space(
        kind: &IMFMediaType,
        native: Option<&IMFMediaType>,
        height: u32,
    ) -> DXGI_COLOR_SPACE_TYPE {
        let value = |key| {
            [Some(kind), native]
                .into_iter()
                .flatten()
                .find_map(|kind| unsafe { kind.GetUINT32(key) }.ok())
                .map(|value| value as i32)
        };
        let full = value(&MF_MT_VIDEO_NOMINAL_RANGE) == Some(MFNominalRange_0_255.0);
        let matrix = value(&MF_MT_YUV_MATRIX).map(MFVideoTransferMatrix);
        let transfer = value(&MF_MT_TRANSFER_FUNCTION).map(MFVideoTransferFunction);
        let wide = [
            MFVideoTransferMatrix_BT2020_10,
            MFVideoTransferMatrix_BT2020_12,
        ]
        .map(Some)
        .contains(&matrix);
        if wide && transfer == Some(MFVideoTransFunc_2084) {
            return DXGI_COLOR_SPACE_YCBCR_STUDIO_G2084_LEFT_P2020;
        }
        if wide && transfer == Some(MFVideoTransFunc_HLG) {
            return DXGI_COLOR_SPACE_YCBCR_STUDIO_GHLG_TOPLEFT_P2020;
        }
        let [studio, whole] = if wide {
            [
                DXGI_COLOR_SPACE_YCBCR_STUDIO_G22_LEFT_P2020,
                DXGI_COLOR_SPACE_YCBCR_FULL_G22_LEFT_P2020,
            ]
        } else if matrix == Some(MFVideoTransferMatrix_BT709)
            || matrix != Some(MFVideoTransferMatrix_BT601) && height >= 720
        {
            [
                DXGI_COLOR_SPACE_YCBCR_STUDIO_G22_LEFT_P709,
                DXGI_COLOR_SPACE_YCBCR_FULL_G22_LEFT_P709,
            ]
        } else {
            [
                DXGI_COLOR_SPACE_YCBCR_STUDIO_G22_LEFT_P601,
                DXGI_COLOR_SPACE_YCBCR_FULL_G22_LEFT_P601,
            ]
        };
        if full { whole } else { studio }
    }

    struct Apartment;

    impl Drop for Apartment {
        fn drop(&mut self) {
            // SAFETY: balances the CoInitializeEx in Reader::open on this same thread
            unsafe { CoUninitialize() };
        }
    }

    fn text(error: windows::core::Error) -> String {
        error.message()
    }

    fn wide(text: &std::ffi::OsStr) -> Vec<u16> {
        text.encode_wide().chain([0]).collect()
    }

    // the source resolver refuses the verbatim paths canonicalize gives
    fn resolvable(path: &std::path::Path) -> std::ffi::OsString {
        match path.to_str().and_then(|text| text.strip_prefix(r"\\?\")) {
            Some(rest) => match rest.strip_prefix(r"UNC\") {
                Some(share) => format!(r"\\{share}").into(),
                None => rest.into(),
            },
            None => path.into(),
        }
    }

    fn started() -> Result<(), String> {
        static STARTED: OnceLock<Result<(), String>> = OnceLock::new();
        STARTED
            .get_or_init(|| {
                let mf = mfplat()?;
                // safety: media foundation stays started for the life of the process
                unsafe { (mf.startup)(MF_VERSION, MFSTARTUP_LITE).ok() }.map_err(text)
            })
            .clone()
    }

    fn apartment() -> Result<Apartment, String> {
        // SAFETY: the decode or sound thread is new, so this is its first COM initialization
        unsafe { CoInitializeEx(None, COINIT_MULTITHREADED) }
            .ok()
            .map_err(text)?;
        let apartment = Apartment;
        started()?;
        Ok(apartment)
    }

    // a stream over bytes the media already holds, so every reader shares them uncopied
    #[implement(IStream)]
    struct Held {
        body: HeldBody,
        at: AtomicU64,
    }

    #[derive(Clone)]
    enum HeldBody {
        Whole(MediaBytes),
        Remote(Arc<RemoteBody>),
    }

    impl HeldBody {
        fn len(&self) -> usize {
            match self {
                Self::Whole(body) => body.len(),
                Self::Remote(body) => body.len(),
            }
        }
    }

    impl ISequentialStream_Impl for Held_Impl {
        fn Read(&self, into: *mut c_void, wanted: u32, read: *mut u32) -> HRESULT {
            let start = (self.at.load(Ordering::Relaxed) as usize).min(self.body.len());
            let count = (wanted as usize).min(self.body.len() - start);
            // SAFETY: the caller hands a buffer of at least the wanted length, and the count
            // stays inside both it and the body
            unsafe {
                match &self.body {
                    HeldBody::Whole(body) => {
                        std::ptr::copy_nonoverlapping(body.as_ptr().add(start), into.cast(), count);
                    }
                    HeldBody::Remote(body) => {
                        // the caller's buffer may never have been written, and a slice must have been
                        into.cast::<u8>().write_bytes(0, count);
                        let into = std::slice::from_raw_parts_mut(into.cast::<u8>(), count);
                        if body.read_at(start, into).is_err() {
                            return STG_E_READFAULT;
                        }
                    }
                }
                if !read.is_null() {
                    *read = count as u32;
                }
            }
            self.at.store((start + count) as u64, Ordering::Relaxed);
            if count < wanted as usize {
                S_FALSE
            } else {
                S_OK
            }
        }

        fn Write(&self, _: *const c_void, _: u32, _: *mut u32) -> HRESULT {
            STG_E_ACCESSDENIED
        }
    }

    impl IStream_Impl for Held_Impl {
        fn Seek(
            &self,
            offset: i64,
            origin: STREAM_SEEK,
            landed: *mut u64,
        ) -> windows::core::Result<()> {
            let base = match origin {
                STREAM_SEEK_SET => 0,
                STREAM_SEEK_CUR => self.at.load(Ordering::Relaxed),
                STREAM_SEEK_END => self.body.len() as u64,
                _ => return Err(STG_E_INVALIDFUNCTION.into()),
            };
            let at = base
                .checked_add_signed(offset)
                .ok_or(windows::core::Error::from(STG_E_INVALIDFUNCTION))?;
            self.at.store(at, Ordering::Relaxed);
            if !landed.is_null() {
                // SAFETY: a non-null landing points at a u64 the caller owns
                unsafe { *landed = at };
            }
            Ok(())
        }

        fn SetSize(&self, _: u64) -> windows::core::Result<()> {
            Err(STG_E_ACCESSDENIED.into())
        }

        fn CopyTo(
            &self,
            _: windows::core::Ref<IStream>,
            _: u64,
            _: *mut u64,
            _: *mut u64,
        ) -> windows::core::Result<()> {
            Err(E_NOTIMPL.into())
        }

        fn Commit(&self, _: &STGC) -> windows::core::Result<()> {
            Ok(())
        }

        fn Revert(&self) -> windows::core::Result<()> {
            Ok(())
        }

        fn LockRegion(&self, _: u64, _: u64, _: &LOCKTYPE) -> windows::core::Result<()> {
            Err(STG_E_INVALIDFUNCTION.into())
        }

        fn UnlockRegion(&self, _: u64, _: u64, _: u32) -> windows::core::Result<()> {
            Err(STG_E_INVALIDFUNCTION.into())
        }

        fn Stat(&self, stat: *mut STATSTG, _: &STATFLAG) -> windows::core::Result<()> {
            if stat.is_null() {
                return Err(E_POINTER.into());
            }
            // SAFETY: a non-null stat points at a STATSTG the caller owns
            unsafe {
                *stat = STATSTG {
                    r#type: STGTY_STREAM.0 as u32,
                    cbSize: self.body.len() as u64,
                    grfMode: STGM_READ,
                    ..Default::default()
                };
            }
            Ok(())
        }

        fn Clone(&self) -> windows::core::Result<IStream> {
            Ok(Held {
                body: self.body.clone(),
                at: AtomicU64::new(self.at.load(Ordering::Relaxed)),
            }
            .into())
        }
    }

    // a source reader with only the given stream selected, or the missing message without one
    unsafe fn source_reader(
        source: &MediaSource,
        attributes: Option<&IMFAttributes>,
        stream: u32,
        missing: &str,
    ) -> Result<IMFSourceReader, String> {
        let mf = mfplat()?;
        let rw = mfreadwrite()?;
        let raw_attributes = attributes.map_or(std::ptr::null_mut(), Interface::as_raw);
        unsafe {
            let mut raw_reader: *mut c_void = std::ptr::null_mut();
            let opened = match source {
                MediaSource::File(path) => {
                    let path = wide(&resolvable(path));
                    (rw.from_url)(PCWSTR(path.as_ptr()), raw_attributes, &mut raw_reader).ok()
                }
                MediaSource::Bytes { mime_type, .. } | MediaSource::Remote { mime_type, .. } => {
                    let stream: IStream = Held {
                        body: match source {
                            MediaSource::Remote { body, .. } => HeldBody::Remote(body.clone()),
                            MediaSource::Bytes { body, .. } => HeldBody::Whole(body.clone()),
                            MediaSource::File(_) => unreachable!("matched above"),
                        },
                        at: AtomicU64::new(0),
                    }
                    .into();
                    let mut raw_bytes: *mut c_void = std::ptr::null_mut();
                    (mf.create_byte_stream)(stream.as_raw(), &mut raw_bytes)
                        .ok()
                        .map_err(text)?;
                    let bytes = (!raw_bytes.is_null())
                        .then(|| IMFByteStream::from_raw(raw_bytes))
                        .ok_or("media foundation gave no byte stream")?;
                    let mime_type = wide(mime_type.as_ref());
                    bytes
                        .cast::<IMFAttributes>()
                        .and_then(|described| {
                            described
                                .SetString(&MF_BYTESTREAM_CONTENT_TYPE, PCWSTR(mime_type.as_ptr()))
                        })
                        .map_err(text)?;
                    (rw.from_byte_stream)(bytes.as_raw(), raw_attributes, &mut raw_reader).ok()
                }
            };
            opened.map_err(text)?;
            let reader = (!raw_reader.is_null())
                .then(|| IMFSourceReader::from_raw(raw_reader))
                .ok_or("media foundation gave no source reader")?;
            reader
                .SetStreamSelection(MF_SOURCE_READER_ALL_STREAMS.0 as u32, false)
                .map_err(text)?;
            reader
                .SetStreamSelection(stream, true)
                .map_err(|_| missing.to_string())?;
            Ok(reader)
        }
    }

    unsafe fn duration(reader: &IMFSourceReader) -> f64 {
        unsafe {
            reader
                .GetPresentationAttribute(MF_SOURCE_READER_MEDIASOURCE.0 as u32, &MF_PD_DURATION)
                .ok()
                .filter(|value| value.Anonymous.Anonymous.vt == VT_UI8)
                .map_or(f64::NAN, |value| {
                    value.Anonymous.Anonymous.Anonymous.uhVal as f64 / TICKS
                })
        }
    }

    // the next sample of a stream and its time, none at the end; a changed output type is
    // reported first so the caller reads it before the sample's data
    fn read_sample(
        reader: &IMFSourceReader,
        stream: u32,
        mut changed: impl FnMut() -> Result<(), String>,
    ) -> Result<Option<(IMFSample, f64)>, String> {
        const MAX_EMPTY_READS: usize = 64;
        let mut empty_reads = 0usize;
        loop {
            let mut flags = 0;
            let mut time = 0;
            let mut sample = None;
            // SAFETY: a synchronous read into locals that outlive the call
            unsafe {
                reader.ReadSample(
                    stream,
                    0,
                    None,
                    Some(&mut flags),
                    Some(&mut time),
                    Some(&mut sample),
                )
            }
            .map_err(text)?;
            let flags = flags as i32;
            if flags & MF_SOURCE_READERF_ERROR.0 != 0 {
                return Err("the media stream failed".to_string());
            }
            if flags & MF_SOURCE_READERF_CURRENTMEDIATYPECHANGED.0 != 0 {
                changed()?;
            }
            if let Some(sample) = sample {
                return Ok(Some((sample, time as f64 / TICKS)));
            }
            if flags & MF_SOURCE_READERF_ENDOFSTREAM.0 != 0 {
                return Ok(None);
            }
            empty_reads += 1;
            if empty_reads > MAX_EMPTY_READS {
                return Ok(None);
            }
        }
    }

    fn seek(reader: &IMFSourceReader, stream: u32, seconds: f64) -> Result<(), String> {
        let clamped = if seconds.is_finite() {
            seconds.max(0.0)
        } else {
            0.0
        };
        let ticks = (clamped * TICKS).clamp(0.0, (i64::MAX / 2) as f64) as i64;
        let set_pos = |pos_ticks: i64| -> Result<(), String> {
            let mut position = PROPVARIANT::default();
            // safety: fills the eight byte integer member that vt_i8 names
            unsafe {
                let value = &mut position.Anonymous.Anonymous;
                value.vt = VT_I8;
                value.Anonymous.hVal = pos_ticks;
                reader
                    .SetCurrentPosition(&GUID::zeroed(), &position)
                    .map_err(text)
            }
        };
        // safety: flushing clears stale decoder/eof state before seeking to a new keyframe
        unsafe {
            let _ = reader.Flush(stream);
        }
        match set_pos(ticks) {
            Ok(()) => Ok(()),
            Err(err) if ticks > 0 => set_pos(0).map_err(|_| err),
            Err(err) => Err(err),
        }
    }

    fn split(packed: u64) -> (u32, u32) {
        ((packed >> 32) as u32, packed as u32)
    }

    // the visible part of a frame, which codecs padding to whole macroblocks keep smaller
    // than the coded size, as 1080 rows of a 1088 row h.264 picture
    unsafe fn picture(kind: &IMFMediaType) -> Result<(Area, (u32, u32)), String> {
        unsafe {
            let coded = split(kind.GetUINT64(&MF_MT_FRAME_SIZE).map_err(text)?);
            let mut aperture = MFVideoArea::default();
            let described = kind
                .GetBlob(
                    &MF_MT_MINIMUM_DISPLAY_APERTURE,
                    std::slice::from_raw_parts_mut(
                        (&raw mut aperture).cast::<u8>(),
                        size_of::<MFVideoArea>(),
                    ),
                    None,
                )
                .is_ok();
            let area = Area {
                left: aperture.OffsetX.value.max(0) as u32,
                top: aperture.OffsetY.value.max(0) as u32,
                width: aperture.Area.cx.max(0) as u32,
                height: aperture.Area.cy.max(0) as u32,
            };
            let inside = area.width > 0
                && area.height > 0
                && area.left + area.width <= coded.0
                && area.top + area.height <= coded.1;
            let whole = Area {
                left: 0,
                top: 0,
                width: coded.0,
                height: coded.1,
            };
            Ok((if described && inside { area } else { whole }, coded))
        }
    }

    impl Reader {
        // opens immediately in software when d3d11 is cold while kicking off background gpu warmup,
        // and uses hardware decoding directly once gpu initialization finishes
        pub(super) fn open(source: &MediaSource) -> Result<Self, String> {
            if let Some(gpu) = GPU.get().and_then(Option::as_ref) {
                if let Ok(reader) = Self::open_on(source, Some(gpu)) {
                    return Ok(reader);
                }
                return Self::open_on(source, None);
            }
            warm_gpu();
            match Self::open_on(source, None) {
                Ok(mut reader) => {
                    if GPU.get().is_none() {
                        reader.upgrade = Some(source.clone());
                    }
                    Ok(reader)
                }
                Err(error) => gpu()
                    .and_then(|gpu| Self::open_on(source, Some(gpu)).ok())
                    .ok_or(error),
            }
        }

        pub(super) fn open_on(
            source: &MediaSource,
            gpu: Option<&'static Gpu>,
        ) -> Result<Self, String> {
            let apartment = apartment()?;
            let stream = Stream::open(source, gpu, gpu.is_some())?;
            Ok(Self {
                stream,
                upgrade: None,
                last_time: None,
                at_start: true,
                _apartment: apartment,
            })
        }

        #[cfg(test)]
        pub(super) fn open_upgradable(source: &MediaSource) -> Result<Self, String> {
            let mut reader = Self::open_on(source, None)?;
            reader.upgrade = Some(source.clone());
            Ok(reader)
        }

        #[cfg(test)]
        pub(super) fn uses_cpu_nv12(&self) -> bool {
            self.stream.cpu_unpack.is_some()
        }

        #[cfg(test)]
        pub(super) fn has_pending(&self) -> bool {
            self.stream.pending.is_some()
        }

        fn upgrade_for_seek(&mut self, seconds: f64) -> bool {
            if self.upgrade.is_none() {
                return false;
            }
            let Some(ready) = GPU.get() else {
                return false;
            };
            let Some(source) = self.upgrade.take() else {
                return false;
            };
            let Some(gpu) = ready.as_ref() else {
                return false;
            };
            let Ok(mut stream) = Stream::open(&source, Some(gpu), false) else {
                return false;
            };
            if seconds > FORWARD_STEP
                && seek(&stream.reader, VIDEO, seconds - stream.shift).is_err()
            {
                return false;
            }
            let Ok(first) = stream.next() else {
                return false;
            };
            stream.pending = first;
            self.stream = stream;
            true
        }

        fn upgrade_for_read(&mut self) -> Option<Option<VideoFrame>> {
            let after = self.last_time?;
            self.upgrade.as_ref()?;
            let ready = GPU.get()?;
            let source = self.upgrade.take()?;
            let gpu = ready.as_ref()?;
            let mut stream = Stream::open(&source, Some(gpu), false).ok()?;
            seek(&stream.reader, VIDEO, (after - stream.shift).max(0.0)).ok()?;
            // advance past already-delivered frames so mid-stream switching drops nothing
            let next = loop {
                match stream.next().ok()? {
                    Some(frame) if frame.time <= after + 0.0005 => continue,
                    other => break other,
                }
            };
            self.stream = stream;
            if let Some(frame) = &next {
                self.last_time = Some(frame.time);
            }
            Some(next)
        }
    }

    impl Stream {
        fn open(
            source: &MediaSource,
            gpu: Option<&'static Gpu>,
            probe_first: bool,
        ) -> Result<Self, String> {
            match gpu {
                Some(gpu) => Self::open_mode(source, Some(gpu), false, probe_first),
                None => Self::open_mode(source, None, false, probe_first)
                    .or_else(|_| Self::open_mode(source, None, true, probe_first)),
            }
        }

        fn open_mode(
            source: &MediaSource,
            gpu: Option<&'static Gpu>,
            video_processing: bool,
            probe_first: bool,
        ) -> Result<Self, String> {
            let mf = mfplat()?;
            // SAFETY: every call below follows the source reader's documented contract, on
            // interfaces this function created and still holds
            unsafe {
                let attributes = if gpu.is_some() || video_processing {
                    let mut raw_attributes: *mut c_void = std::ptr::null_mut();
                    (mf.create_attributes)(&mut raw_attributes, 2)
                        .ok()
                        .map_err(text)?;
                    let attributes: IMFAttributes = (!raw_attributes.is_null())
                        .then(|| IMFAttributes::from_raw(raw_attributes))
                        .ok_or("media foundation gave no attribute store")?;
                    match gpu {
                        Some(gpu) => {
                            attributes
                                .SetUnknown(&MF_SOURCE_READER_D3D_MANAGER, &gpu.manager)
                                .map_err(text)?;
                            attributes
                                .SetUINT32(&MF_READWRITE_ENABLE_HARDWARE_TRANSFORMS, 1)
                                .map_err(text)?;
                        }
                        None => attributes
                            // the advanced processor would also resample to the frame rate the
                            // container claims, which webm files often get wrong
                            .SetUINT32(&MF_SOURCE_READER_ENABLE_VIDEO_PROCESSING, 1)
                            .map_err(text)?,
                    }
                    Some(attributes)
                } else {
                    None
                };
                let reader = source_reader(
                    source,
                    attributes.as_ref(),
                    VIDEO,
                    "the media has no video stream",
                )?;
                let native = reader
                    .GetNativeMediaType(VIDEO, 0)
                    .map_err(|_| "the media has no video stream".to_string())?;
                let (shown, _) = picture(&native)?;
                let aspect = native
                    .GetUINT64(&MF_MT_PIXEL_ASPECT_RATIO)
                    .map_or((1, 1), split);
                let (width, height) = natural_size(shown.width, shown.height, aspect);
                let mut raw_output: *mut c_void = std::ptr::null_mut();
                (mf.create_media_type)(&mut raw_output).ok().map_err(text)?;
                let output = (!raw_output.is_null())
                    .then(|| IMFMediaType::from_raw(raw_output))
                    .ok_or("media foundation gave no media type")?;
                output
                    .SetGUID(&MF_MT_MAJOR_TYPE, &MFMediaType_Video)
                    .map_err(text)?;
                let deliver = |subtype| {
                    output.SetGUID(&MF_MT_SUBTYPE, subtype)?;
                    reader.SetCurrentMediaType(VIDEO, None, &output)
                };
                let hdr = [MFVideoTransFunc_2084.0, MFVideoTransFunc_HLG.0]
                    .map(|transfer| Ok(transfer as u32))
                    .contains(&native.GetUINT32(&MF_MT_TRANSFER_FUNCTION));
                match gpu {
                    // ten bit decoders give p010 only, and others would cut pq to eight bits
                    Some(_) if hdr => {
                        deliver(&MFVideoFormat_P010).or_else(|_| deliver(&MFVideoFormat_NV12))
                    }
                    Some(_) => {
                        deliver(&MFVideoFormat_NV12).or_else(|_| deliver(&MFVideoFormat_P010))
                    }
                    None if !video_processing => {
                        if hdr {
                            return Err("hdr software decoding needs video processing".to_string());
                        }
                        deliver(&MFVideoFormat_NV12)
                    }
                    None => deliver(&MFVideoFormat_RGB32),
                }
                .map_err(text)?;
                let headers = headers(source);
                let shift = edit_shift(&headers, b"vide").unwrap_or(0.0);
                let duration = fragmented_end(&headers, b"vide")
                    .map_or_else(|| duration(&reader), |end| end + shift);
                let mut opened = Self {
                    reader,
                    info: MediaInfo {
                        duration,
                        width,
                        height,
                    },
                    coded: (0, 0),
                    stride: 0,
                    picture: shown,
                    gpu,
                    converter: None,
                    cpu_unpack: None,
                    pending: None,
                    frame_duration: None,
                    shift,
                };
                opened.take_format()?;
                if gpu.is_none() && !video_processing && opened.cpu_unpack.is_none() {
                    return Err(
                        "the colour space is unsupported by software nv12 unpack".to_string()
                    );
                }
                if probe_first {
                    opened.pending = opened.next()?;
                }
                Ok(opened)
            }
        }

        fn take_format(&mut self) -> Result<(), String> {
            // SAFETY: reads attributes of the type the reader now delivers
            unsafe {
                let current = self.reader.GetCurrentMediaType(VIDEO).map_err(text)?;
                (self.picture, self.coded) = picture(&current)?;
                let subtype = current.GetGUID(&MF_MT_SUBTYPE).ok();
                let is_nv12 = subtype == Some(MFVideoFormat_NV12);
                let default_stride = if is_nv12 {
                    self.coded.0 as i32
                } else {
                    self.coded.0 as i32 * 4
                };
                self.stride = current
                    .GetUINT32(&MF_MT_DEFAULT_STRIDE)
                    .map_or(default_stride, |stride| stride as i32);
                let native = self.reader.GetNativeMediaType(VIDEO, 0).ok();
                if let Some(gpu) = self.gpu {
                    self.cpu_unpack = None;
                    self.converter = Some(Converter::new(
                        gpu,
                        &current,
                        native.as_ref(),
                        self.picture,
                        self.coded,
                    )?);
                } else if is_nv12 {
                    let space = color_space(&current, native.as_ref(), self.picture.height);
                    self.cpu_unpack =
                        unpacking_rows(space, self.picture, self.coded).map(CpuUnpack::from_rows);
                } else {
                    self.cpu_unpack = None;
                }
            }
            Ok(())
        }

        fn next(&mut self) -> Result<Option<VideoFrame>, String> {
            let reader = self.reader.clone();
            let Some((sample, time)) = read_sample(&reader, VIDEO, || self.take_format())? else {
                return Ok(None);
            };
            // SAFETY: the sample came from the read above and is still held
            let (bgra, surface) = unsafe {
                if !self.info.duration.is_finite() {
                    self.frame_duration = sample
                        .GetSampleDuration()
                        .ok()
                        .filter(|&ticks| ticks > 0)
                        .map(|ticks| ticks as f64 / TICKS);
                }
                match (self.gpu, self.converter.as_mut()) {
                    (Some(gpu), Some(converter)) => {
                        let picture: Arc<dyn VideoSurface> = converter.convert(gpu, &sample)?;
                        (Vec::new(), Some(picture))
                    }
                    _ => (
                        self.copy(&sample.ConvertToContiguousBuffer().map_err(text)?)?,
                        None,
                    ),
                }
            };
            Ok(Some(VideoFrame {
                time: time + self.shift,
                width: self.picture.width,
                height: self.picture.height,
                bgra,
                surface,
            }))
        }

        fn copy(&self, buffer: &IMFMediaBuffer) -> Result<Vec<u8>, String> {
            if let Some(matrix) = self.cpu_unpack {
                return self.copy_nv12(buffer, matrix);
            }
            let Area {
                left,
                top,
                width,
                height,
            } = self.picture;
            let row = width as usize * 4;
            let (skip, rows) = (left as usize * 4, height as usize);
            let coded = (self.coded.0 as usize * 4, self.coded.1 as usize);
            let mut bgra = Vec::with_capacity(row * rows);
            // SAFETY: the lock pins the buffer while the rows are read, each row read lies
            // inside the pitch and length the lock reported, and every lock is unlocked
            unsafe {
                if let Ok(planar) = buffer.cast::<IMF2DBuffer>() {
                    let mut first = std::ptr::null_mut();
                    let mut pitch = 0;
                    planar.Lock2D(&mut first, &mut pitch).map_err(text)?;
                    if pitch.unsigned_abs() as usize >= coded.0 {
                        for y in top as usize..top as usize + rows {
                            let start = first.offset(y as isize * pitch as isize).add(skip);
                            bgra.extend_from_slice(std::slice::from_raw_parts(start, row));
                        }
                    }
                    planar.Unlock2D().map_err(text)?;
                } else {
                    let mut start = std::ptr::null_mut();
                    let mut length = 0;
                    buffer
                        .Lock(&mut start, None, Some(&mut length))
                        .map_err(text)?;
                    let pitch = self.stride.unsigned_abs() as usize;
                    if pitch >= coded.0 && length as usize >= pitch * coded.1 {
                        let bytes = std::slice::from_raw_parts(start, length as usize);
                        for y in top as usize..top as usize + rows {
                            // a negative stride stores the bottom row first
                            let line = if self.stride < 0 { coded.1 - 1 - y } else { y };
                            bgra.extend_from_slice(&bytes[line * pitch + skip..][..row]);
                        }
                    }
                    buffer.Unlock().map_err(text)?;
                }
            }
            if bgra.is_empty() {
                return Err("the decoder gave a frame narrower than its picture".to_string());
            }
            // media foundation rgb32 leaves the fourth byte undefined; normalize opaque alpha
            for pixel in bgra.as_chunks_mut::<4>().0 {
                pixel[3] = 255;
            }
            Ok(bgra)
        }

        fn copy_nv12(&self, buffer: &IMFMediaBuffer, matrix: CpuUnpack) -> Result<Vec<u8>, String> {
            let coded_h = self.coded.1 as usize;
            let uv_rows = coded_h / 2;
            // safety: the lock pins the buffer while y and uv planes are read, and every lock is
            // unlocked before returning; media foundation lays uv immediately after pitch * coded_h
            unsafe {
                if let Ok(planar) = buffer.cast::<IMF2DBuffer>() {
                    let mut first = std::ptr::null_mut();
                    let mut pitch = 0;
                    planar.Lock2D(&mut first, &mut pitch).map_err(text)?;
                    let unpacked = if pitch > 0 && pitch as usize >= self.coded.0 as usize {
                        let pitch = pitch as usize;
                        let y_len = pitch * coded_h;
                        let uv_len = pitch * uv_rows;
                        let y_plane = std::slice::from_raw_parts(first, y_len);
                        let uv_plane = std::slice::from_raw_parts(first.add(y_len), uv_len);
                        unpack_nv12(y_plane, uv_plane, pitch, self.coded, self.picture, matrix)
                    } else {
                        Err("the decoder gave a frame narrower than its picture".to_string())
                    };
                    planar.Unlock2D().map_err(text)?;
                    return unpacked;
                }
                let mut start = std::ptr::null_mut();
                let mut length = 0;
                buffer
                    .Lock(&mut start, None, Some(&mut length))
                    .map_err(text)?;
                let pitch = self.stride.unsigned_abs() as usize;
                let y_len = pitch * coded_h;
                let uv_len = pitch * uv_rows;
                let unpacked = if self.stride > 0
                    && pitch >= self.coded.0 as usize
                    && length as usize >= y_len + uv_len
                {
                    let bytes = std::slice::from_raw_parts(start, length as usize);
                    unpack_nv12(
                        &bytes[..y_len],
                        &bytes[y_len..y_len + uv_len],
                        pitch,
                        self.coded,
                        self.picture,
                        matrix,
                    )
                } else {
                    Err("the decoder gave a frame narrower than its picture".to_string())
                };
                buffer.Unlock().map_err(text)?;
                unpacked
            }
        }
    }

    impl VideoReader for Reader {
        fn info(&self) -> MediaInfo {
            self.stream.info
        }

        fn last_frame_duration(&self) -> Option<f64> {
            self.stream.frame_duration
        }

        fn seek(&mut self, seconds: f64) -> Result<(), String> {
            let target = if seconds.is_finite() {
                seconds.max(0.0)
            } else {
                0.0
            };
            let clamped =
                if self.stream.info.duration.is_finite() && self.stream.info.duration > 0.0 {
                    target.min(self.stream.info.duration)
                } else {
                    target
                };
            if self.upgrade_for_seek(clamped) {
                self.last_time = None;
                self.at_start = false;
                return Ok(());
            }
            if let Some(frame) = &self.stream.pending
                && frame.time <= clamped + NEAR
                && clamped - frame.time <= FORWARD_STEP
            {
                // keep the probed start frame so short initial seeks avoid flushing the decoder
                self.last_time = None;
                return Ok(());
            }
            if self.stream.pending.is_none() && self.at_start && clamped <= FORWARD_STEP {
                // a freshly opened reader already sits at the stream start
                self.last_time = None;
                return Ok(());
            }
            self.stream.pending = None;
            self.last_time = None;
            self.at_start = false;
            seek(&self.stream.reader, VIDEO, clamped - self.stream.shift)
        }

        fn read(&mut self) -> Result<Option<VideoFrame>, String> {
            self.at_start = false;
            if let Some(frame) = self.stream.pending.take() {
                self.last_time = Some(frame.time);
                return Ok(Some(frame));
            }
            if let Some(upgraded) = self.upgrade_for_read() {
                return Ok(upgraded);
            }
            let frame = self.stream.next()?;
            if let Some(frame) = &frame {
                self.last_time = Some(frame.time);
            }
            Ok(frame)
        }
    }

    pub(super) struct Sound {
        reader: IMFSourceReader,
        info: AudioInfo,
        webm: Option<(f64, f64)>,
        next_time: f64,
        // seconds the mp4 edit list moves the sound by
        shift: f64,
        // declared last so the reader is released before the apartment closes
        _apartment: Apartment,
    }

    // SAFETY: the engine opens, reads and drops a sound on one thread, the apartment open joined
    unsafe impl Send for Sound {}

    // the rate and channels the decoder gives, as 32 bit floats
    fn layout(reader: &IMFSourceReader) -> Result<(u32, u16), String> {
        // SAFETY: reads attributes of the type the reader now delivers
        unsafe {
            let current = reader.GetCurrentMediaType(AUDIO).map_err(text)?;
            let bits = current
                .GetUINT32(&MF_MT_AUDIO_BITS_PER_SAMPLE)
                .map_err(text)?;
            let rate = current
                .GetUINT32(&MF_MT_AUDIO_SAMPLES_PER_SECOND)
                .map_err(text)?;
            let channels = current.GetUINT32(&MF_MT_AUDIO_NUM_CHANNELS).map_err(text)?;
            match (bits, u16::try_from(channels)) {
                (32, Ok(channels)) => Ok((rate, channels)),
                _ => Err(format!(
                    "the decoder gave {channels} channels of {bits} bit sound"
                )),
            }
        }
    }

    impl Sound {
        pub(super) fn open(source: &MediaSource) -> Result<Self, String> {
            let apartment = apartment()?;
            let mf = mfplat()?;
            // SAFETY: every call below follows the source reader's documented contract, on
            // interfaces this function created and still holds
            unsafe {
                let reader = source_reader(source, None, AUDIO, "the media has no sound")?;
                let mut raw_output: *mut c_void = std::ptr::null_mut();
                (mf.create_media_type)(&mut raw_output).ok().map_err(text)?;
                let output = (!raw_output.is_null())
                    .then(|| IMFMediaType::from_raw(raw_output))
                    .ok_or("media foundation gave no media type")?;
                output
                    .SetGUID(&MF_MT_MAJOR_TYPE, &MFMediaType_Audio)
                    .map_err(text)?;
                // the rate and channels stay the source's, the engine fits them to the speakers
                output
                    .SetGUID(&MF_MT_SUBTYPE, &MFAudioFormat_Float)
                    .map_err(text)?;
                reader
                    .SetCurrentMediaType(AUDIO, None, &output)
                    .map_err(text)?;
                let (rate, channels) = layout(&reader)?;
                let headers = headers(source);
                let shift = edit_shift(&headers, b"soun").unwrap_or(0.0);
                let duration = fragmented_end(&headers, b"soun")
                    .map_or_else(|| duration(&reader), |end| end + shift);
                Ok(Self {
                    info: AudioInfo {
                        rate,
                        channels,
                        duration,
                    },
                    webm: source.webm_audio_timing(),
                    next_time: 0.0,
                    reader,
                    shift,
                    _apartment: apartment,
                })
            }
        }
    }

    impl AudioReader for Sound {
        fn info(&self) -> AudioInfo {
            self.info
        }

        fn seek(&mut self, seconds: f64) -> Result<(), String> {
            self.next_time = 0.0;
            seek(&self.reader, AUDIO, seconds - self.shift)
        }

        fn read(&mut self) -> Result<Option<AudioChunk>, String> {
            let expected = (self.info.rate, self.info.channels);
            let changed = || match layout(&self.reader)? {
                layout if layout == expected => Ok(()),
                _ => Err("the media's sound changed its rate or channels".to_string()),
            };
            let Some((sample, time)) = read_sample(&self.reader, AUDIO, changed)? else {
                return Ok(None);
            };
            let mut samples = Vec::new();
            // SAFETY: the lock pins the buffer while its bytes are read, and is unlocked
            unsafe {
                let buffer = sample.ConvertToContiguousBuffer().map_err(text)?;
                let mut start = std::ptr::null_mut();
                let mut length = 0;
                buffer
                    .Lock(&mut start, None, Some(&mut length))
                    .map_err(text)?;
                let bytes = std::slice::from_raw_parts(start, length as usize);
                samples.extend(
                    bytes
                        .as_chunks::<4>()
                        .0
                        .iter()
                        .map(|&sample| f32::from_ne_bytes(sample)),
                );
                buffer.Unlock().map_err(text)?;
            }
            let mut time = time + self.shift;
            if let Some((delay, end)) = self.webm {
                // media foundation drops the priming samples but keeps the block timestamps
                let rate = f64::from(self.info.rate);
                let channels = usize::from(self.info.channels);
                let frames = ((end - time) * rate).round() as usize;
                if frames == 0 {
                    return Ok(None);
                }
                samples.truncate(frames.saturating_mul(channels));
                time = (time - delay).max(0.0);
                if (time - self.next_time).abs() <= 0.001_001 {
                    time = self.next_time;
                }
                self.next_time = time + (samples.len() / channels) as f64 / rate;
            }
            Ok(Some(AudioChunk { time, samples }))
        }
    }
}

#[cfg(any(target_os = "windows", test))]
mod mp4 {
    use super::MediaSource;

    // the movie and fragment headers of an mp4, in file order, read until the boxes stop parsing
    pub(super) fn headers(source: &MediaSource) -> Vec<([u8; 4], Vec<u8>)> {
        use std::io::{Cursor, Read, Seek, SeekFrom};

        // a header this large is none worth reading whole
        const LIMIT: u64 = 64 << 20;

        fn walk(mut file: impl Read + Seek, whole: bool) -> Vec<([u8; 4], Vec<u8>)> {
            let mut found = Vec::new();
            let mut next = || -> Option<()> {
                let mut head = [0; 8];
                file.read_exact(&mut head).ok()?;
                let mut size = u64::from(u32::from_be_bytes(head[..4].try_into().ok()?));
                let mut header = 8;
                if size == 1 {
                    let mut large = [0; 8];
                    file.read_exact(&mut large).ok()?;
                    size = u64::from_be_bytes(large);
                    header = 16;
                }
                let body = size.checked_sub(header)?;
                let kind: [u8; 4] = head[4..].try_into().ok()?;
                if [*b"moov", *b"moof"].contains(&kind) {
                    if body > LIMIT {
                        return None;
                    }
                    let mut data = vec![0; body as usize];
                    file.read_exact(&mut data).ok()?;
                    // a non-fragmented movie has no mvex child and carries no moof boxes after moov
                    // and the fragments of a file still on its server are too far apart to visit
                    let stop = kind == *b"moov" && (!whole || child(&data, b"mvex").is_none());
                    found.push((kind, data));
                    if stop {
                        return None;
                    }
                } else {
                    file.seek(SeekFrom::Current(i64::try_from(body).ok()?))
                        .ok()?;
                }
                Some(())
            };
            while next().is_some() {}
            found
        }

        match source {
            MediaSource::File(path) => {
                std::fs::File::open(path).map_or_else(|_| Vec::new(), |file| walk(file, true))
            }
            MediaSource::Bytes { body, .. } => walk(Cursor::new(&body[..]), true),
            MediaSource::Remote { body, .. } => walk(body.reader(), false),
        }
    }

    fn children(mut data: &[u8]) -> impl Iterator<Item = (&[u8], &[u8])> {
        std::iter::from_fn(move || {
            let size = u32::from_be_bytes(data.get(..4)?.try_into().ok()?) as usize;
            let (kind, body) = (data.get(4..8)?, data.get(8..size)?);
            data = &data[size..];
            Some((kind, body))
        })
    }

    fn child<'a>(data: &'a [u8], name: &[u8]) -> Option<&'a [u8]> {
        children(data)
            .find(|(kind, _)| *kind == name)
            .map(|(_, body)| body)
    }

    fn number(data: &[u8], at: usize, wide: bool) -> Option<i64> {
        Some(if wide {
            i64::from_be_bytes(data.get(at..at + 8)?.try_into().ok()?)
        } else {
            i64::from(i32::from_be_bytes(data.get(at..at + 4)?.try_into().ok()?))
        })
    }

    fn unsigned(data: &[u8], at: usize) -> Option<u32> {
        Some(u32::from_be_bytes(data.get(at..at + 4)?.try_into().ok()?))
    }

    // mvhd and mdhd put the timescale after a version byte, flags and two dates
    fn timescale(header: &[u8]) -> Option<f64> {
        let scale = unsigned(header, if header.first()? == &1 { 20 } else { 12 })?;
        (scale > 0).then_some(f64::from(scale))
    }

    fn movie(headers: &[([u8; 4], Vec<u8>)]) -> Option<&[u8]> {
        headers
            .iter()
            .find(|(kind, _)| kind == b"moov")
            .map(|(_, body)| &body[..])
    }

    fn track<'a>(moov: &'a [u8], handler: &[u8; 4]) -> Option<&'a [u8]> {
        children(moov)
            .filter(|(kind, _)| *kind == b"trak")
            .find(|(_, trak)| {
                child(trak, b"mdia")
                    .and_then(|mdia| child(mdia, b"hdlr"))
                    .and_then(|hdlr| hdlr.get(8..12))
                    == Some(handler)
            })
            .map(|(_, trak)| trak)
    }

    // media foundation's mp4 source ignores a track's edit list, which ffmpeg and chromium apply; an
    // x264 file with b-frames would otherwise start its pictures two frames late, and aac its sound
    // 1024 samples of encoder priming late
    pub(super) fn edit_shift(headers: &[([u8; 4], Vec<u8>)], handler: &[u8; 4]) -> Option<f64> {
        let moov = movie(headers)?;
        let movie_scale = timescale(child(moov, b"mvhd")?)?;
        let track = track(moov, handler)?;
        let media_scale = timescale(child(child(track, b"mdia")?, b"mdhd")?)?;
        let list = child(child(track, b"edts")?, b"elst")?;
        let wide = list.first()? == &1;
        let count = unsigned(list, 4)? as usize;
        let entry = if wide { 20 } else { 12 };
        let needed = count.checked_mul(entry).and_then(|n| n.checked_add(8))?;
        if needed > list.len() {
            return None;
        }
        let mut delay = 0.0;
        for index in 0..count {
            let at = 8 + index * entry;
            let duration = number(list, at, wide)?;
            let media_time = number(list, at + if wide { 8 } else { 4 }, wide)?;
            if media_time == -1 {
                delay += (duration.max(0) as f64) / movie_scale;
            } else {
                return Some(delay - media_time as f64 / media_scale);
            }
        }
        None
    }

    // media foundation dates a fragmented mp4's end at its last fragment's start plus one sample, so
    // the track's end is summed from its fragments as ffmpeg does
    pub(super) fn fragmented_end(headers: &[([u8; 4], Vec<u8>)], handler: &[u8; 4]) -> Option<f64> {
        let moov = movie(headers)?;
        let extends = child(moov, b"mvex")?;
        let track = track(moov, handler)?;
        let tkhd = child(track, b"tkhd")?;
        let id = unsigned(tkhd, if tkhd.first()? == &1 { 20 } else { 12 })?;
        let scale = timescale(child(child(track, b"mdia")?, b"mdhd")?)?;
        let fallback = children(extends)
            .filter(|(kind, _)| *kind == b"trex")
            .find(|(_, trex)| unsigned(trex, 4) == Some(id))
            .and_then(|(_, trex)| unsigned(trex, 12))
            .unwrap_or(0);
        let mut end = 0u64;
        let fragments = headers.iter().filter(|(kind, _)| kind == b"moof");
        for (_, moof) in fragments {
            for (_, traf) in children(moof).filter(|(kind, _)| *kind == b"traf") {
                let tfhd = child(traf, b"tfhd")?;
                if unsigned(tfhd, 4)? != id {
                    continue;
                }
                let flags = unsigned(tfhd, 0)? & 0xff_ffff;
                let at = 8 + 8 * usize::from(flags & 1 != 0) + 4 * usize::from(flags & 2 != 0);
                let default = if flags & 8 != 0 {
                    unsigned(tfhd, at)?
                } else {
                    fallback
                };
                if let Some(tfdt) = child(traf, b"tfdt") {
                    end = if tfdt.first()? == &1 {
                        number(tfdt, 4, true)?.max(0) as u64
                    } else {
                        u64::from(unsigned(tfdt, 4)?)
                    };
                }
                for (_, trun) in children(traf).filter(|(kind, _)| *kind == b"trun") {
                    let flags = unsigned(trun, 0)? & 0xff_ffff;
                    let count = u64::from(unsigned(trun, 4)?);
                    if flags & 0x100 == 0 {
                        end = end.saturating_add(count * u64::from(default));
                        continue;
                    }
                    let first =
                        8 + 4 * usize::from(flags & 1 != 0) + 4 * usize::from(flags & 4 != 0);
                    let stride = 4 * (flags & 0xf00).count_ones() as usize;
                    for sample in 0..count as usize {
                        let duration = unsigned(trun, first + sample * stride)?;
                        end = end.saturating_add(u64::from(duration));
                    }
                }
            }
        }
        (end > 0).then_some(end as f64 / scale)
    }
}

#[cfg(target_os = "macos")]
#[path = "video/macos.rs"]
mod platform;

#[cfg(not(any(target_os = "windows", target_os = "macos")))]
mod platform {
    use super::annexb;
    use super::audio_config;
    use super::{
        AudioChunk, AudioDecoderConfig, AudioEncoderConfig, AudioInfo, AudioPacketDecoder,
        AudioPacketEncoder, AudioReader, CodecCapabilityDetail, CodecCapabilityMatrix,
        DecodedAudioData, DecodedVideoFrame, EncodedAudioChunk, EncodedChunkKind,
        EncodedVideoChunk, MediaCodec, MediaInfo, MediaSource, VideoDecoderConfig,
        VideoEncoderConfig, VideoFrame, VideoPacketDecoder, VideoPacketEncoder, VideoReader,
    };
    use ceri_engine::MediaBytes;
    use std::ffi::{CStr, CString, c_char, c_int, c_uint, c_void};
    use std::sync::OnceLock;
    use std::time::{Duration, Instant};

    pub(super) fn warm_gpu() {}

    pub(super) fn codec_capability_matrix() -> CodecCapabilityMatrix {
        #[cfg(target_pointer_width = "64")]
        {
            ffmpeg::codec_capability_matrix()
        }
        #[cfg(not(target_pointer_width = "64"))]
        {
            CodecCapabilityMatrix::default()
        }
    }

    pub(super) fn open_video_decoder(
        config: &VideoDecoderConfig,
    ) -> Result<Box<dyn VideoPacketDecoder>, String> {
        #[cfg(target_pointer_width = "64")]
        {
            ffmpeg::open_video_decoder(config)
        }
        #[cfg(not(target_pointer_width = "64"))]
        {
            let _ = config;
            Err("packet video decoding requires 64-bit ffmpeg".to_string())
        }
    }

    pub(super) fn open_audio_decoder(
        config: &AudioDecoderConfig,
    ) -> Result<Box<dyn AudioPacketDecoder>, String> {
        #[cfg(target_pointer_width = "64")]
        {
            ffmpeg::open_audio_decoder(config)
        }
        #[cfg(not(target_pointer_width = "64"))]
        {
            let _ = config;
            Err("packet audio decoding requires 64-bit ffmpeg".to_string())
        }
    }

    pub(super) fn encoder_capability_matrix() -> CodecCapabilityMatrix {
        #[cfg(target_pointer_width = "64")]
        {
            ffmpeg::encoder_capability_matrix()
        }
        #[cfg(not(target_pointer_width = "64"))]
        {
            CodecCapabilityMatrix::default()
        }
    }

    pub(super) fn open_video_encoder(
        config: &VideoEncoderConfig,
    ) -> Result<Box<dyn VideoPacketEncoder>, String> {
        #[cfg(target_pointer_width = "64")]
        {
            ffmpeg::open_video_encoder(config)
        }
        #[cfg(not(target_pointer_width = "64"))]
        {
            let _ = config;
            Err("packet video encoding requires 64-bit ffmpeg".to_string())
        }
    }

    pub(super) fn open_audio_encoder(
        config: &AudioEncoderConfig,
    ) -> Result<Box<dyn AudioPacketEncoder>, String> {
        #[cfg(target_pointer_width = "64")]
        {
            ffmpeg::open_audio_encoder(config)
        }
        #[cfg(not(target_pointer_width = "64"))]
        {
            let _ = config;
            Err("packet audio encoding requires 64-bit ffmpeg".to_string())
        }
    }

    pub(super) const TYPES: &[&str] = &[
        "video/mp4",
        "video/webm",
        "video/ogg",
        "video/x-matroska",
        "audio/mp4",
        "audio/mpeg",
        "audio/aac",
        "audio/webm",
        "audio/ogg",
    ];

    const RTLD_NOW: c_int = 2;
    const STATE_NULL: c_int = 1;
    const STATE_PAUSED: c_int = 3;
    const STATE_PLAYING: c_int = 4;
    const STATE_CHANGE_FAILURE: c_int = 0;
    const STATE_CHANGE_ASYNC: c_int = 2;
    const FORMAT_TIME: c_int = 3;
    const SEEK_FLUSH: c_int = 1;
    const SEEK_ACCURATE: c_int = 2;
    const MAP_READ: c_int = 1;
    const MESSAGE_ERROR: c_int = 1 << 1;
    const MESSAGE_WARNING: c_int = 1 << 2;
    const PARSE_ERROR_DELAYED_LINK: c_int = 7;
    const CLOCK_TIME_NONE: u64 = u64::MAX;
    const NANOSECONDS: f64 = 1e9;
    // how long a pipeline may sit without a frame, an end or an error before it counts as stuck
    const STALL: Duration = Duration::from_secs(10);
    const POLL: u64 = 100_000_000;

    // videoscale squares anamorphic pixels, so the sink's size is the natural one
    const PICTURES: &str = "decodebin ! videoconvert ! videoscale ! \
        video/x-raw,format=BGRx,pixel-aspect-ratio=1/1 ! \
        appsink name=sink sync=false max-buffers=3 enable-last-sample=false";
    // the rate and channels stay the source's, the engine fits them to the speakers
    const SOUND: &str = "decodebin ! audioconvert ! \
        audio/x-raw,format=F32LE,layout=interleaved ! \
        appsink name=sink sync=false max-buffers=8 enable-last-sample=false";
    const SIZE: [&CStr; 2] = [c"width", c"height"];
    const LAYOUT: [&CStr; 2] = [c"rate", c"channels"];

    #[repr(C)]
    struct MiniObject {
        kind: usize,
        refcount: c_int,
        lockstate: c_int,
        flags: c_uint,
        copy: *mut c_void,
        dispose: *mut c_void,
        free: *mut c_void,
        priv_uint: c_uint,
        priv_pointer: *mut c_void,
    }

    // the head of GstBuffer, which gstreamer 1.x keeps stable
    #[repr(C)]
    struct Buffer {
        object: MiniObject,
        pool: *mut c_void,
        pts: u64,
        dts: u64,
        duration: u64,
    }

    #[repr(C)]
    struct MapInfo {
        memory: *mut c_void,
        flags: c_int,
        data: *const u8,
        size: usize,
        maxsize: usize,
        user_data: [*mut c_void; 4],
        reserved: [*mut c_void; 4],
    }

    #[repr(C)]
    struct Message {
        object: MiniObject,
        kind: c_int,
    }

    #[repr(C)]
    struct GError {
        domain: u32,
        code: c_int,
        message: *const c_char,
    }

    type Object = *mut c_void;

    // libgstreamer and libgstapp, loaded at first use so a system without them still runs,
    // and only its videos fail; each name is the C function the field calls
    struct Gst {
        gst_init_check: unsafe extern "C" fn(*mut c_int, *mut c_void, *mut *mut GError) -> c_int,
        gst_parse_launch: unsafe extern "C" fn(*const c_char, *mut *mut GError) -> Object,
        gst_bin_get_by_name: unsafe extern "C" fn(Object, *const c_char) -> Object,
        g_object_set: unsafe extern "C" fn(Object, *const c_char, ...),
        g_object_unref: unsafe extern "C" fn(Object),
        g_error_free: unsafe extern "C" fn(*mut GError),
        gst_object_unref: unsafe extern "C" fn(Object),
        gst_mini_object_unref: unsafe extern "C" fn(Object),
        gst_element_set_state: unsafe extern "C" fn(Object, c_int) -> c_int,
        gst_element_get_state: unsafe extern "C" fn(Object, *mut c_int, *mut c_int, u64) -> c_int,
        gst_element_query_duration: unsafe extern "C" fn(Object, c_int, *mut i64) -> c_int,
        gst_element_seek_simple: unsafe extern "C" fn(Object, c_int, c_int, i64) -> c_int,
        gst_element_get_bus: unsafe extern "C" fn(Object) -> Object,
        gst_element_get_static_pad: unsafe extern "C" fn(Object, *const c_char) -> Object,
        gst_pad_get_current_caps: unsafe extern "C" fn(Object) -> Object,
        gst_bus_pop_filtered: unsafe extern "C" fn(Object, c_int) -> Object,
        gst_message_parse_error: unsafe extern "C" fn(Object, *mut *mut GError, *mut *mut c_char),
        gst_message_parse_warning: unsafe extern "C" fn(Object, *mut *mut GError, *mut *mut c_char),
        gst_parse_error_quark: unsafe extern "C" fn() -> u32,
        gst_app_sink_try_pull_sample: unsafe extern "C" fn(Object, u64) -> Object,
        gst_app_sink_is_eos: unsafe extern "C" fn(Object) -> c_int,
        gst_sample_get_buffer: unsafe extern "C" fn(Object) -> *mut Buffer,
        gst_sample_get_caps: unsafe extern "C" fn(Object) -> Object,
        gst_caps_get_structure: unsafe extern "C" fn(Object, c_uint) -> Object,
        gst_structure_get_int: unsafe extern "C" fn(Object, *const c_char, *mut c_int) -> c_int,
        gst_buffer_map: unsafe extern "C" fn(*mut Buffer, *mut MapInfo, c_int) -> c_int,
        gst_buffer_unmap: unsafe extern "C" fn(*mut Buffer, *mut MapInfo),
    }

    unsafe extern "C" {
        fn dlopen(name: *const c_char, flags: c_int) -> *mut c_void;
        fn dlsym(library: *mut c_void, name: *const c_char) -> *mut c_void;
    }

    macro_rules! load {
        ($library:expr, $($name:ident),* $(,)?) => {{
            let library = $library;
            Gst {
                $($name: {
                    let symbol = dlsym(library, concat!(stringify!($name), "\0").as_ptr().cast());
                    if symbol.is_null() {
                        return None;
                    }
                    // the field the struct declares gives the signature
                    #[allow(clippy::missing_transmute_annotations)]
                    let function = std::mem::transmute::<*mut c_void, _>(symbol);
                    function
                },)*
            }
        }};
    }

    fn gst() -> Result<&'static Gst, String> {
        static GST: OnceLock<Option<Gst>> = OnceLock::new();
        GST.get_or_init(|| {
            // SAFETY: the libraries stay loaded for the life of the process, dlsym on gstapp
            // also finds what it links (gstreamer, gobject, glib), and each symbol is cast to
            // the signature its header declares
            unsafe {
                if dlopen(c"libgstreamer-1.0.so.0".as_ptr(), RTLD_NOW).is_null() {
                    return None;
                }
                let library = dlopen(c"libgstapp-1.0.so.0".as_ptr(), RTLD_NOW);
                if library.is_null() {
                    return None;
                }
                let gst = load!(
                    library,
                    gst_init_check,
                    gst_parse_launch,
                    gst_bin_get_by_name,
                    g_object_set,
                    g_object_unref,
                    g_error_free,
                    gst_object_unref,
                    gst_mini_object_unref,
                    gst_element_set_state,
                    gst_element_get_state,
                    gst_element_query_duration,
                    gst_element_seek_simple,
                    gst_element_get_bus,
                    gst_element_get_static_pad,
                    gst_pad_get_current_caps,
                    gst_bus_pop_filtered,
                    gst_message_parse_error,
                    gst_message_parse_warning,
                    gst_parse_error_quark,
                    gst_app_sink_try_pull_sample,
                    gst_app_sink_is_eos,
                    gst_sample_get_buffer,
                    gst_sample_get_caps,
                    gst_caps_get_structure,
                    gst_structure_get_int,
                    gst_buffer_map,
                    gst_buffer_unmap,
                );
                let mut error = std::ptr::null_mut();
                if (gst.gst_init_check)(std::ptr::null_mut(), std::ptr::null_mut(), &mut error) == 0
                {
                    if !error.is_null() {
                        (gst.g_error_free)(error);
                    }
                    return None;
                }
                Some(gst)
            }
        })
        .as_ref()
        .ok_or_else(|| "gstreamer is not installed".to_string())
    }

    type MemoryStream = unsafe extern "C" fn(*const c_void, isize, *mut c_void) -> Object;

    // gio's g_memory_input_stream_new_from_data, which giostreamsrc reads bytes in memory through
    fn memory_stream() -> Result<MemoryStream, String> {
        static NEW: OnceLock<Option<MemoryStream>> = OnceLock::new();
        // SAFETY: the library stays loaded for the life of the process, and the symbol is cast
        // to the signature its header declares
        NEW.get_or_init(|| unsafe {
            let library = dlopen(c"libgio-2.0.so.0".as_ptr(), RTLD_NOW);
            if library.is_null() {
                return None;
            }
            let symbol = dlsym(library, c"g_memory_input_stream_new_from_data".as_ptr());
            (!symbol.is_null()).then(|| std::mem::transmute::<*mut c_void, MemoryStream>(symbol))
        })
        .ok_or_else(|| "gio is not installed".to_string())
    }

    // a pipeline from the source to one appsink, prerolled so the sink's caps are settled
    struct Pipeline {
        gst: &'static Gst,
        pipeline: Object,
        sink: Object,
        bus: Object,
        // bytes in memory the source reads, kept until the pipeline is gone
        held: Option<MediaBytes>,
    }

    // SAFETY: gstreamer objects are thread safe, and the engine uses a reader on one thread
    unsafe impl Send for Pipeline {}

    impl Pipeline {
        fn open(source: &MediaSource, decoding: &str) -> Result<Self, String> {
            let gst = gst()?;
            let (element, location, held) = match source {
                MediaSource::File(path) => (
                    "filesrc",
                    Some(
                        CString::new(path.as_os_str().as_encoded_bytes())
                            .map_err(|_| "the media path holds a nul byte".to_string())?,
                    ),
                    None,
                ),
                MediaSource::Bytes { body, .. } => ("giostreamsrc", None, Some(body.clone())),
                MediaSource::Remote { .. } => return Err("the source has not settled".to_string()),
            };
            let stream = match &held {
                Some(_) => Some(memory_stream()?),
                None => None,
            };
            let description = CString::new(format!("{element} name=source ! {decoding}"))
                .map_err(|_| "the pipeline holds a nul byte".to_string())?;
            // SAFETY: each object is checked before use and released by Drop, which runs as
            // soon as the pipeline exists
            unsafe {
                let mut error = std::ptr::null_mut();
                let pipeline = (gst.gst_parse_launch)(description.as_ptr(), &mut error);
                if !error.is_null() {
                    let message = take_error(gst, error);
                    if !pipeline.is_null() {
                        (gst.gst_object_unref)(pipeline);
                    }
                    return Err(message);
                }
                let opened = Self {
                    gst,
                    pipeline,
                    sink: (gst.gst_bin_get_by_name)(pipeline, c"sink".as_ptr()),
                    bus: (gst.gst_element_get_bus)(pipeline),
                    held,
                };
                let source = (gst.gst_bin_get_by_name)(pipeline, c"source".as_ptr());
                if source.is_null() || opened.sink.is_null() || opened.bus.is_null() {
                    return Err("gstreamer could not build the pipeline".to_string());
                }
                if let Some(location) = &location {
                    (gst.g_object_set)(
                        source,
                        c"location".as_ptr(),
                        location.as_ptr(),
                        std::ptr::null::<c_char>(),
                    );
                }
                if let (Some(body), Some(new)) = (&opened.held, stream) {
                    // the stream reads the bytes in place, and they outlive the pipeline
                    let stream = new(
                        body.as_ptr().cast(),
                        body.len() as isize,
                        std::ptr::null_mut(),
                    );
                    (gst.g_object_set)(
                        source,
                        c"stream".as_ptr(),
                        stream,
                        std::ptr::null::<c_char>(),
                    );
                    (gst.g_object_unref)(stream);
                }
                (gst.gst_object_unref)(source);
                let start = Instant::now();
                let mut state = (gst.gst_element_set_state)(pipeline, STATE_PAUSED);
                while state == STATE_CHANGE_ASYNC {
                    state = (gst.gst_element_get_state)(
                        pipeline,
                        std::ptr::null_mut(),
                        std::ptr::null_mut(),
                        POLL,
                    );
                    if state == STATE_CHANGE_ASYNC {
                        if let Some(error) = opened.error(true) {
                            return Err(error);
                        }
                        if start.elapsed() >= STALL {
                            return Err("gstreamer timed out opening the media".to_string());
                        }
                    }
                }
                if state == STATE_CHANGE_FAILURE {
                    return Err(opened
                        .error(true)
                        .unwrap_or_else(|| "gstreamer could not open the media".to_string()));
                }
                Ok(opened)
            }
        }

        // two whole fields of the caps the sink agreed on
        fn negotiated(&self, names: [&CStr; 2]) -> Option<(u32, u32)> {
            let gst = self.gst;
            // SAFETY: the sink is alive until Drop, and the pad and caps are released
            unsafe {
                let pad = (gst.gst_element_get_static_pad)(self.sink, c"sink".as_ptr());
                if pad.is_null() {
                    return None;
                }
                let caps = (gst.gst_pad_get_current_caps)(pad);
                (gst.gst_object_unref)(pad);
                if caps.is_null() {
                    return None;
                }
                let fields = caps_fields(gst, caps, names);
                (gst.gst_mini_object_unref)(caps);
                fields
            }
        }

        fn duration(&self, source: &MediaSource) -> f64 {
            // during preroll gstreamer may only know the end of the packets queued so far
            if let Some(duration) = source.webm_duration() {
                return duration;
            }
            let mut duration = 0;
            // SAFETY: the pipeline is alive until Drop
            let known = unsafe {
                (self.gst.gst_element_query_duration)(self.pipeline, FORMAT_TIME, &mut duration)
            };
            if known != 0 && duration >= 0 {
                duration as f64 / NANOSECONDS
            } else {
                f64::NAN
            }
        }

        fn play(&self) -> Result<(), String> {
            // SAFETY: the pipeline is alive until Drop
            if unsafe { (self.gst.gst_element_set_state)(self.pipeline, STATE_PLAYING) }
                == STATE_CHANGE_FAILURE
            {
                return Err(self
                    .error(false)
                    .unwrap_or_else(|| "gstreamer could not play the media".to_string()));
            }
            Ok(())
        }

        fn error(&self, opening: bool) -> Option<String> {
            let gst = self.gst;
            // decodebin can finish exposing its pads without linking the requested track
            let filter = if opening {
                MESSAGE_ERROR | MESSAGE_WARNING
            } else {
                MESSAGE_ERROR
            };
            // the bus owns each message until popped, then the parsed error belongs to us
            unsafe {
                loop {
                    let message = (gst.gst_bus_pop_filtered)(self.bus, filter);
                    if message.is_null() {
                        return None;
                    }
                    let warning = (*message.cast::<Message>()).kind == MESSAGE_WARNING;
                    let parse = if warning {
                        gst.gst_message_parse_warning
                    } else {
                        gst.gst_message_parse_error
                    };
                    let mut error = std::ptr::null_mut();
                    parse(message, &mut error, std::ptr::null_mut());
                    (gst.gst_mini_object_unref)(message);
                    if !warning
                        || (!error.is_null()
                            && (*error).domain == (gst.gst_parse_error_quark)()
                            && (*error).code == PARSE_ERROR_DELAYED_LINK)
                    {
                        return Some(take_error(gst, error));
                    }
                    if !error.is_null() {
                        (gst.g_error_free)(error);
                    }
                }
            }
        }

        fn seek(&self, seconds: f64) -> Result<(), String> {
            let nanoseconds = (seconds.max(0.0) * NANOSECONDS) as i64;
            // SAFETY: the pipeline is alive until Drop
            let sought = unsafe {
                (self.gst.gst_element_seek_simple)(
                    self.pipeline,
                    FORMAT_TIME,
                    SEEK_FLUSH | SEEK_ACCURATE,
                    nanoseconds,
                )
            };
            if sought == 0 {
                return Err("gstreamer could not seek".to_string());
            }
            Ok(())
        }

        // the next sample's caps, time, duration and bytes, none at the end
        fn pull<T>(
            &self,
            take: impl FnOnce(Object, Option<f64>, Option<f64>, &[u8]) -> Result<T, String>,
        ) -> Result<Option<T>, String> {
            let gst = self.gst;
            let started = Instant::now();
            // SAFETY: the sink and bus are alive until Drop, each sample is released, and the
            // mapped bytes are read only while mapped
            unsafe {
                loop {
                    let sample = (gst.gst_app_sink_try_pull_sample)(self.sink, POLL);
                    if !sample.is_null() {
                        let buffer = (gst.gst_sample_get_buffer)(sample);
                        let mut map = std::mem::zeroed::<MapInfo>();
                        let taken = if buffer.is_null()
                            || (gst.gst_buffer_map)(buffer, &mut map, MAP_READ) == 0
                        {
                            Err("gstreamer gave a sample it could not map".to_string())
                        } else {
                            let pts = (*buffer).pts;
                            let time = (pts != CLOCK_TIME_NONE).then_some(pts as f64 / NANOSECONDS);
                            let duration = (*buffer).duration;
                            let duration = (duration != CLOCK_TIME_NONE && duration > 0)
                                .then_some(duration as f64 / NANOSECONDS);
                            let bytes = match map.size {
                                0 => &[][..],
                                size => std::slice::from_raw_parts(map.data, size),
                            };
                            let taken =
                                take((gst.gst_sample_get_caps)(sample), time, duration, bytes);
                            (gst.gst_buffer_unmap)(buffer, &mut map);
                            taken
                        };
                        (gst.gst_mini_object_unref)(sample);
                        return taken.map(Some);
                    }
                    if (gst.gst_app_sink_is_eos)(self.sink) != 0 {
                        return Ok(None);
                    }
                    if let Some(error) = self.error(false) {
                        return Err(error);
                    }
                    if started.elapsed() > STALL {
                        return Err("gstreamer stopped giving samples".to_string());
                    }
                }
            }
        }
    }

    impl Drop for Pipeline {
        fn drop(&mut self) {
            // SAFETY: each object is released once, after the pipeline stops using them
            unsafe {
                if !self.pipeline.is_null() {
                    (self.gst.gst_element_set_state)(self.pipeline, STATE_NULL);
                }
                for object in [self.sink, self.bus, self.pipeline] {
                    if !object.is_null() {
                        (self.gst.gst_object_unref)(object);
                    }
                }
            }
        }
    }

    // two whole, positive fields of a caps' first structure
    unsafe fn caps_fields(gst: &Gst, caps: Object, names: [&CStr; 2]) -> Option<(u32, u32)> {
        unsafe {
            if caps.is_null() {
                return None;
            }
            let structure = (gst.gst_caps_get_structure)(caps, 0);
            if structure.is_null() {
                return None;
            }
            let mut values = [0; 2];
            for (name, value) in names.iter().zip(&mut values) {
                if (gst.gst_structure_get_int)(structure, name.as_ptr(), value) == 0 || *value <= 0
                {
                    return None;
                }
            }
            Some((values[0] as u32, values[1] as u32))
        }
    }

    unsafe fn take_error(gst: &Gst, error: *mut GError) -> String {
        unsafe {
            if error.is_null() {
                return "gstreamer failed without saying why".to_string();
            }
            let message = CStr::from_ptr((*error).message)
                .to_string_lossy()
                .into_owned();
            (gst.g_error_free)(error);
            message
        }
    }

    pub(super) struct GstReader {
        pipeline: Pipeline,
        info: MediaInfo,
        last: f64,
        frame_duration: Option<f64>,
    }

    impl GstReader {
        fn open(source: &MediaSource) -> Result<Self, String> {
            let pipeline = Pipeline::open(source, PICTURES)?;
            let (width, height) = pipeline
                .negotiated(SIZE)
                .ok_or("the media has no video stream gstreamer can decode")?;
            let info = MediaInfo {
                duration: pipeline.duration(source),
                width,
                height,
            };
            pipeline.play()?;
            Ok(Self {
                pipeline,
                info,
                last: 0.0,
                frame_duration: None,
            })
        }
    }

    impl VideoReader for GstReader {
        fn info(&self) -> MediaInfo {
            self.info
        }

        fn last_frame_duration(&self) -> Option<f64> {
            self.frame_duration
        }

        fn seek(&mut self, seconds: f64) -> Result<(), String> {
            self.pipeline.seek(seconds)
        }

        fn read(&mut self) -> Result<Option<VideoFrame>, String> {
            let gst = self.pipeline.gst;
            let last = &mut self.last;
            self.pipeline.pull(|caps, time, duration, bytes| {
                self.frame_duration = duration;
                // SAFETY: the caps belong to the sample pull still holds
                let (width, height) = unsafe { caps_fields(gst, caps, SIZE) }
                    .ok_or("gstreamer gave a frame without a size")?;
                if let Some(time) = time {
                    *last = time;
                }
                let row = width as usize * 4;
                let rows = height as usize;
                let pitch = bytes.len().checked_div(rows).unwrap_or(0);
                if pitch < row {
                    return Err("gstreamer gave a frame smaller than its picture".to_string());
                }
                let mut bgra = Vec::with_capacity(row * rows);
                for line in bytes.chunks(pitch).take(rows) {
                    bgra.extend_from_slice(&line[..row]);
                }
                for pixel in bgra.as_chunks_mut::<4>().0 {
                    pixel[3] = 255;
                }
                Ok(VideoFrame {
                    time: *last,
                    width,
                    height,
                    bgra,
                    surface: None,
                })
            })
        }
    }

    #[test]
    fn gstreamer_rejects_an_absent_track_even_when_another_sink_keeps_playing() {
        let source = |bytes: &'static [u8]| MediaSource::Bytes {
            body: MediaBytes::Static(bytes),
            mime_type: "video/webm".into(),
        };
        // consume the picture stream so the demuxer cannot signal an unlinked source
        let both = "decodebin name=decoder ! audioconvert ! appsink name=sink sync=false \
                    decoder. ! video/x-raw ! fakesink sync=false";
        let voiced = source(include_bytes!("../tests/fixtures/voiced.webm"));
        let silent = source(include_bytes!("../tests/fixtures/reel.webm"));
        let pipeline = Pipeline::open(&voiced, both).unwrap();
        assert!(pipeline.negotiated(LAYOUT).is_some());
        let started = Instant::now();
        assert!(Pipeline::open(&silent, both).is_err());
        assert!(started.elapsed() < Duration::from_secs(2));
    }

    #[test]
    fn gstreamer_uses_the_declared_duration_or_waits_for_the_last_sample() {
        let source = |bytes: &'static [u8]| MediaSource::Bytes {
            body: MediaBytes::Static(bytes),
            mime_type: "video/webm".into(),
        };
        let declared = source(include_bytes!("../tests/fixtures/reel.webm"));
        assert_eq!(GstReader::open(&declared).unwrap().info().duration, 1.0);
        let stream = source(include_bytes!("../tests/fixtures/stream-av.webm"));
        let mut video = GstReader::open(&stream).unwrap();
        let mut audio = GstSound::open(&stream).unwrap();
        assert!(video.info().duration.is_nan());
        assert!(audio.info().duration.is_nan());
        let mut end = 0.0;
        while let Some(frame) = video.read().unwrap() {
            end = frame.time + video.last_frame_duration().unwrap();
        }
        assert!((end - 0.3).abs() < 1e-6);
        let mut frames = 0;
        while let Some(chunk) = audio.read().unwrap() {
            assert!((chunk.time - frames as f64 / 48_000.0).abs() < 1e-6);
            frames += chunk.samples.len();
        }
        assert_eq!(frames, 15_048);
    }

    pub(super) struct GstSound {
        pipeline: Pipeline,
        info: AudioInfo,
        // where the next chunk starts when its buffer carries no time
        next: f64,
    }

    impl GstSound {
        fn open(source: &MediaSource) -> Result<Self, String> {
            let pipeline = Pipeline::open(source, SOUND)?;
            let (rate, channels) = pipeline
                .negotiated(LAYOUT)
                .ok_or("the media has no sound gstreamer can decode")?;
            let info = AudioInfo {
                rate,
                channels: u16::try_from(channels)
                    .map_err(|_| format!("the media's sound has {channels} channels"))?,
                duration: pipeline.duration(source),
            };
            pipeline.play()?;
            Ok(Self {
                pipeline,
                info,
                next: 0.0,
            })
        }
    }

    impl AudioReader for GstSound {
        fn info(&self) -> AudioInfo {
            self.info
        }

        fn seek(&mut self, seconds: f64) -> Result<(), String> {
            self.pipeline.seek(seconds)
        }

        fn read(&mut self) -> Result<Option<AudioChunk>, String> {
            let gst = self.pipeline.gst;
            let info = self.info;
            let next = &mut self.next;
            self.pipeline.pull(|caps, time, _, bytes| {
                // SAFETY: the caps belong to the sample pull still holds
                let layout = unsafe { caps_fields(gst, caps, LAYOUT) };
                if layout != Some((info.rate, u32::from(info.channels))) {
                    return Err("the media's sound changed its rate or channels".to_string());
                }
                let time = time
                    .filter(|t| (*t - *next).abs() > 0.001_001)
                    .unwrap_or(*next);
                let samples: Vec<f32> = bytes
                    .as_chunks::<4>()
                    .0
                    .iter()
                    .map(|&sample| f32::from_le_bytes(sample))
                    .collect();
                *next = time
                    + (samples.len() / usize::from(info.channels)) as f64 / f64::from(info.rate);
                Ok(AudioChunk { time, samples })
            })
        }
    }

    #[cfg(target_pointer_width = "64")]
    pub(super) mod ffmpeg {
        use super::super::hdr::{
            DEFAULT_PEAK_NITS, HdrSpec, HdrTransfer, scale_bgra_bilinear, unpack_nv12_hdr,
            unpack_p010le_hdr, unpack_yuv420p10le_hdr,
        };
        use super::super::nv12::{Area, CpuUnpack, natural_size, unpack_nv12, ycbcr_rows};
        use super::super::yuv_encode;
        use super::super::{
            EncodedAudioPacket, EncodedVideoPacket, HardwareAcceleration, VideoEncodeOptions,
        };
        use super::annexb::{self, AvccConfig};
        use super::audio_config;
        use super::{
            AudioChunk, AudioDecoderConfig, AudioEncoderConfig, AudioInfo, AudioPacketDecoder,
            AudioPacketEncoder, AudioReader, CodecCapabilityDetail, CodecCapabilityMatrix,
            DecodedAudioData, DecodedVideoFrame, EncodedAudioChunk, EncodedChunkKind,
            EncodedVideoChunk, MediaCodec, MediaInfo, MediaSource, VideoDecoderConfig,
            VideoEncoderConfig, VideoFrame, VideoPacketDecoder, VideoPacketEncoder, VideoReader,
            dlopen, dlsym,
        };
        use ceri_engine::MediaBytes;
        use std::ffi::{CString, c_char, c_int, c_uint, c_void};
        use std::sync::OnceLock;

        const RTLD_NOW: c_int = 2;
        const AVFORMAT_MAJOR: c_uint = 61;
        const AVCODEC_MAJOR: c_uint = 61;
        const AVUTIL_MAJOR: c_uint = 59;
        const SWSCALE_MAJOR: c_uint = 8;
        const SWRESAMPLE_MAJOR: c_uint = 5;

        const AVMEDIA_TYPE_VIDEO: c_int = 0;
        const AVMEDIA_TYPE_AUDIO: c_int = 1;
        const AVSEEK_FLAG_BACKWARD: c_int = 1;
        const AVSEEK_SIZE: c_int = 0x10000;
        const AVSEEK_FORCE: c_int = 0x20000;
        const SEEK_SET: c_int = 0;
        const SEEK_CUR: c_int = 1;
        const SEEK_END: c_int = 2;
        const AV_NOPTS_VALUE: i64 = i64::MIN;
        const AV_TIME_BASE: f64 = 1_000_000.0;
        const AV_LOG_QUIET: c_int = -8;
        const SWS_BILINEAR: c_int = 2;
        const AV_FRAME_FLAG_CORRUPT: c_int = 1 << 0;
        const AV_FRAME_FLAG_DISCARD: c_int = 1 << 2;
        const AV_COL_RANGE_JPEG: c_int = 2;
        const AV_COL_PRI_BT709: c_int = 1;
        const AV_COL_PRI_UNSPECIFIED: c_int = 2;
        const AV_COL_TRC_UNSPECIFIED: c_int = 2;
        const AV_COL_TRC_SMPTE2084: c_int = 16;
        const AV_COL_TRC_ARIB_STD_B67: c_int = 18;
        const AV_COL_SPC_BT709: c_int = 1;
        const AV_COL_SPC_FCC: c_int = 4;
        const AV_COL_SPC_BT470BG: c_int = 5;
        const AV_COL_SPC_SMPTE170M: c_int = 6;
        const AV_COL_SPC_SMPTE240M: c_int = 7;
        const AV_COL_SPC_BT2020_NCL: c_int = 9;
        const AV_COL_SPC_BT2020_CL: c_int = 10;
        const AV_FRAME_DATA_MASTERING_DISPLAY_METADATA: c_int = 11;
        const AV_FRAME_DATA_CONTENT_LIGHT_LEVEL: c_int = 14;
        const SWS_CS_ITU709: c_int = 1;
        const SWS_CS_FCC: c_int = 4;
        const SWS_CS_ITU601: c_int = 5;
        const SWS_CS_SMPTE240M: c_int = 7;
        const SWS_CS_BT2020: c_int = 9;
        const MAX_VIDEO_SIDE: u32 = 8192;
        const MAX_VIDEO_PIXELS: usize = 33_554_432;
        const MAX_AUDIO_CHANNELS: c_int = 16;
        const MAX_AUDIO_FRAME_SAMPLES: usize = 1_048_576;
        const MAX_DEMUX_PACKETS_PER_FRAME: usize = 4096;
        const MAX_DISCARDED_FRAMES_PER_CALL: usize = 1024;
        const MAX_DECODE_ERRORS_CONSECUTIVE: usize = 64;
        const AVERROR_EAGAIN: c_int = -11;
        const AVERROR_EINVAL: i64 = -22;
        const AVERROR_STREAM_NOT_FOUND: c_int = -i32::from_le_bytes([0xf8, b'S', b'T', b'R']);
        const AVERROR_EOF: c_int = -((b'E' as c_int)
            | ((b'O' as c_int) << 8)
            | ((b'F' as c_int) << 16)
            | ((b' ' as c_int) << 24));
        const AVIO_BUF_SIZE: usize = 32 * 1024;
        const NEAR: f64 = 0.0005;
        const FORWARD_STEP: f64 = 0.5;
        const AV_CODEC_HW_CONFIG_METHOD_HW_DEVICE_CTX: c_int = 0x01;

        #[repr(C)]
        struct AvCodecHwConfig {
            pix_fmt: c_int,
            methods: c_int,
            device_type: c_int,
        }

        #[repr(C)]
        struct AvOptionHead {
            name: *const c_char,
            help: *const c_char,
            offset: c_int,
            opt_type: c_int,
        }

        #[derive(Clone, Debug, PartialEq, Eq)]
        pub(in crate::video) struct VaapiProbe {
            pub(in crate::video) libva_loaded: bool,
            pub(in crate::video) ffmpeg_vaapi_type: Option<i32>,
            pub(in crate::video) hw_device_ctx_offset: Option<usize>,
            pub(in crate::video) render_node: Option<String>,
            pub(in crate::video) device_ready: bool,
            pub(in crate::video) detail: String,
        }

        struct VaapiApi {
            av_hwdevice_ctx_create: unsafe extern "C" fn(
                *mut *mut c_void,
                c_int,
                *const c_char,
                *mut c_void,
                c_int,
            ) -> c_int,
            av_hwframe_transfer_data:
                unsafe extern "C" fn(*mut AvFrame, *const AvFrame, c_int) -> c_int,
            av_buffer_ref: unsafe extern "C" fn(*mut c_void) -> *mut c_void,
            av_buffer_unref: unsafe extern "C" fn(*mut *mut c_void),
            avcodec_get_hw_config:
                unsafe extern "C" fn(*const c_void, c_int) -> *const AvCodecHwConfig,
            vaapi_device_type: c_int,
            pix_fmt_vaapi: c_int,
            hw_device_ctx_offset: usize,
        }

        #[repr(C)]
        #[derive(Clone, Copy, Default)]
        pub(in crate::video) struct AvRational {
            pub(in crate::video) num: c_int,
            pub(in crate::video) den: c_int,
        }

        #[repr(C)]
        #[derive(Clone, Copy)]
        pub(in crate::video) struct AvChannelLayout {
            pub(in crate::video) order: c_int,
            pub(in crate::video) nb_channels: c_int,
            pub(in crate::video) u: u64,
            pub(in crate::video) opaque: *mut c_void,
        }

        impl Default for AvChannelLayout {
            fn default() -> Self {
                Self {
                    order: 0,
                    nb_channels: 0,
                    u: 0,
                    opaque: std::ptr::null_mut(),
                }
            }
        }

        // public head of AVIOContext in libavformat 61
        #[repr(C)]
        pub(in crate::video) struct AvIoContext {
            pub(in crate::video) av_class: *const c_void,
            pub(in crate::video) buffer: *mut u8,
        }

        // public head of AVFormatContext in libavformat 61
        #[repr(C)]
        pub(in crate::video) struct AvFormatContext {
            pub(in crate::video) av_class: *const c_void,
            pub(in crate::video) iformat: *const c_void,
            pub(in crate::video) oformat: *const c_void,
            pub(in crate::video) priv_data: *mut c_void,
            pub(in crate::video) pb: *mut AvIoContext,
            pub(in crate::video) ctx_flags: c_int,
            pub(in crate::video) nb_streams: c_uint,
            pub(in crate::video) streams: *mut *mut AvStream,
            pub(in crate::video) nb_stream_groups: c_uint,
            pub(in crate::video) stream_groups: *mut *mut c_void,
            pub(in crate::video) nb_chapters: c_uint,
            pub(in crate::video) chapters: *mut *mut c_void,
            pub(in crate::video) url: *mut c_char,
            pub(in crate::video) start_time: i64,
            pub(in crate::video) duration: i64,
        }

        // public head of AVCodecParameters in libavcodec 61
        #[repr(C)]
        pub(in crate::video) struct AvCodecParametersHead {
            pub(in crate::video) codec_type: c_int,
            pub(in crate::video) codec_id: c_int,
        }

        // public layout of codec parameters in libavcodec 61 (allocated/freed via avcodec_parameters_*)
        #[repr(C)]
        pub(in crate::video) struct AvCodecParameters {
            codec_type: c_int,
            codec_id: c_int,
            codec_tag: u32,
            extradata: *mut u8,
            extradata_size: c_int,
            coded_side_data: *mut c_void,
            nb_coded_side_data: c_int,
            format: c_int,
            bit_rate: i64,
            bits_per_coded_sample: c_int,
            bits_per_raw_sample: c_int,
            profile: c_int,
            level: c_int,
            width: c_int,
            height: c_int,
            sample_aspect_ratio: AvRational,
            framerate: AvRational,
            field_order: c_int,
            color_range: c_int,
            color_primaries: c_int,
            color_trc: c_int,
            color_space: c_int,
            chroma_location: c_int,
            video_delay: c_int,
            ch_layout: AvChannelLayout,
            sample_rate: c_int,
            block_align: c_int,
            frame_size: c_int,
            initial_padding: c_int,
            trailing_padding: c_int,
            seek_preroll: c_int,
        }

        // public layout of AVDictionaryEntry in libavutil 59
        #[repr(C)]
        pub(in crate::video) struct AvDictionaryEntry {
            pub(in crate::video) key: *mut c_char,
            pub(in crate::video) value: *mut c_char,
        }

        // public head of AVStream in libavformat 61
        #[repr(C)]
        pub(in crate::video) struct AvStream {
            pub(in crate::video) av_class: *const c_void,
            pub(in crate::video) index: c_int,
            pub(in crate::video) id: c_int,
            pub(in crate::video) codecpar: *mut c_void,
            pub(in crate::video) priv_data: *mut c_void,
            pub(in crate::video) time_base: AvRational,
            pub(in crate::video) start_time: i64,
            pub(in crate::video) duration: i64,
            pub(in crate::video) nb_frames: i64,
            pub(in crate::video) disposition: c_int,
            pub(in crate::video) discard: c_int,
            pub(in crate::video) sample_aspect_ratio: AvRational,
            pub(in crate::video) metadata: *mut c_void,
        }

        // public head of AVPacket in libavcodec 61
        #[repr(C)]
        pub(in crate::video) struct AvPacket {
            pub(in crate::video) buf: *mut c_void,
            pub(in crate::video) pts: i64,
            pub(in crate::video) dts: i64,
            pub(in crate::video) data: *mut u8,
            pub(in crate::video) size: c_int,
            pub(in crate::video) stream_index: c_int,
            pub(in crate::video) flags: c_int,
            pub(in crate::video) side_data: *mut c_void,
            pub(in crate::video) side_data_elems: c_int,
            pub(in crate::video) duration: i64,
        }

        // public head of AVFrame in libavutil 59
        #[repr(C)]
        pub(in crate::video) struct AvFrame {
            pub(in crate::video) data: [*mut u8; 8],
            pub(in crate::video) linesize: [c_int; 8],
            pub(in crate::video) extended_data: *mut *mut u8,
            pub(in crate::video) width: c_int,
            pub(in crate::video) height: c_int,
            pub(in crate::video) nb_samples: c_int,
            pub(in crate::video) format: c_int,
            pub(in crate::video) key_frame: c_int,
            pub(in crate::video) pict_type: c_int,
            pub(in crate::video) sample_aspect_ratio: AvRational,
            pub(in crate::video) pts: i64,
            pub(in crate::video) pkt_dts: i64,
            pub(in crate::video) time_base: AvRational,
            pub(in crate::video) quality: c_int,
            pub(in crate::video) opaque: *mut c_void,
            pub(in crate::video) repeat_pict: c_int,
            pub(in crate::video) interlaced_frame: c_int,
            pub(in crate::video) top_field_first: c_int,
            pub(in crate::video) palette_has_changed: c_int,
            pub(in crate::video) sample_rate: c_int,
            pub(in crate::video) buf: [*mut c_void; 8],
            pub(in crate::video) extended_buf: *mut *mut c_void,
            pub(in crate::video) nb_extended_buf: c_int,
            pub(in crate::video) side_data: *mut *mut c_void,
            pub(in crate::video) nb_side_data: c_int,
            pub(in crate::video) flags: c_int,
            pub(in crate::video) color_range: c_int,
            pub(in crate::video) color_primaries: c_int,
            pub(in crate::video) color_trc: c_int,
            pub(in crate::video) colorspace: c_int,
            pub(in crate::video) chroma_location: c_int,
            pub(in crate::video) best_effort_timestamp: i64,
            pub(in crate::video) pkt_pos: i64,
            pub(in crate::video) metadata: *mut c_void,
            pub(in crate::video) decode_error_flags: c_int,
            pub(in crate::video) pkt_size: c_int,
            pub(in crate::video) hw_frames_ctx: *mut c_void,
            pub(in crate::video) opaque_ref: *mut c_void,
            pub(in crate::video) crop_top: usize,
            pub(in crate::video) crop_bottom: usize,
            pub(in crate::video) crop_left: usize,
            pub(in crate::video) crop_right: usize,
            pub(in crate::video) private_ref: *mut c_void,
            pub(in crate::video) ch_layout: AvChannelLayout,
        }

        // public head of frame side data in libavutil 59
        #[repr(C)]
        pub(in crate::video) struct AvFrameSideData {
            pub(in crate::video) kind: c_int,
            pub(in crate::video) data: *mut u8,
            pub(in crate::video) size: usize,
        }

        // public layout of content light level metadata in libavutil 59
        #[repr(C)]
        pub(in crate::video) struct AvContentLightMetadata {
            pub(in crate::video) max_cll: c_uint,
            pub(in crate::video) max_fall: c_uint,
        }

        // public layout of mastering display metadata in libavutil 59
        #[repr(C)]
        pub(in crate::video) struct AvMasteringDisplayMetadata {
            pub(in crate::video) display_primaries: [[AvRational; 2]; 3],
            pub(in crate::video) white_point: [AvRational; 2],
            pub(in crate::video) min_luminance: AvRational,
            pub(in crate::video) max_luminance: AvRational,
            pub(in crate::video) has_primaries: c_int,
            pub(in crate::video) has_luminance: c_int,
        }

        type ReadPacketFn = unsafe extern "C" fn(*mut c_void, *mut u8, c_int) -> c_int;
        type SeekPacketFn = unsafe extern "C" fn(*mut c_void, i64, c_int) -> i64;

        struct Ffmpeg {
            avformat_alloc_context: unsafe extern "C" fn() -> *mut AvFormatContext,
            avformat_open_input: unsafe extern "C" fn(
                *mut *mut AvFormatContext,
                *const c_char,
                *const c_void,
                *mut *mut c_void,
            ) -> c_int,
            avformat_find_stream_info:
                unsafe extern "C" fn(*mut AvFormatContext, *mut *mut c_void) -> c_int,
            av_find_best_stream: unsafe extern "C" fn(
                *mut AvFormatContext,
                c_int,
                c_int,
                c_int,
                *mut *const c_void,
                c_int,
            ) -> c_int,
            av_read_frame: unsafe extern "C" fn(*mut AvFormatContext, *mut AvPacket) -> c_int,
            av_seek_frame: unsafe extern "C" fn(*mut AvFormatContext, c_int, i64, c_int) -> c_int,
            avformat_close_input: unsafe extern "C" fn(*mut *mut AvFormatContext),
            av_guess_sample_aspect_ratio: unsafe extern "C" fn(
                *mut AvFormatContext,
                *mut AvStream,
                *mut AvFrame,
            ) -> AvRational,
            avio_alloc_context: unsafe extern "C" fn(
                *mut u8,
                c_int,
                c_int,
                *mut c_void,
                Option<ReadPacketFn>,
                *const c_void,
                Option<SeekPacketFn>,
            ) -> *mut AvIoContext,
            avio_context_free: unsafe extern "C" fn(*mut *mut AvIoContext),

            avcodec_find_decoder_by_name: unsafe extern "C" fn(*const c_char) -> *const c_void,
            avcodec_find_encoder_by_name:
                Option<unsafe extern "C" fn(*const c_char) -> *const c_void>,
            avcodec_get_name: unsafe extern "C" fn(c_int) -> *const c_char,
            avcodec_alloc_context3: unsafe extern "C" fn(*const c_void) -> *mut c_void,
            avcodec_parameters_alloc: Option<unsafe extern "C" fn() -> *mut AvCodecParameters>,
            avcodec_parameters_free: Option<unsafe extern "C" fn(*mut *mut AvCodecParameters)>,
            avcodec_parameters_to_context:
                unsafe extern "C" fn(*mut c_void, *const c_void) -> c_int,
            avcodec_parameters_from_context:
                Option<unsafe extern "C" fn(*mut AvCodecParameters, *const c_void) -> c_int>,
            avcodec_open2:
                unsafe extern "C" fn(*mut c_void, *const c_void, *mut *mut c_void) -> c_int,
            avcodec_flush_buffers: unsafe extern "C" fn(*mut c_void),
            avcodec_send_packet: unsafe extern "C" fn(*mut c_void, *const AvPacket) -> c_int,
            avcodec_receive_frame: unsafe extern "C" fn(*mut c_void, *mut AvFrame) -> c_int,
            avcodec_send_frame: Option<unsafe extern "C" fn(*mut c_void, *const AvFrame) -> c_int>,
            avcodec_receive_packet:
                Option<unsafe extern "C" fn(*mut c_void, *mut AvPacket) -> c_int>,
            avcodec_free_context: unsafe extern "C" fn(*mut *mut c_void),
            av_packet_alloc: unsafe extern "C" fn() -> *mut AvPacket,
            av_new_packet: Option<unsafe extern "C" fn(*mut AvPacket, c_int) -> c_int>,
            av_packet_unref: unsafe extern "C" fn(*mut AvPacket),
            av_packet_free: unsafe extern "C" fn(*mut *mut AvPacket),

            av_frame_alloc: unsafe extern "C" fn() -> *mut AvFrame,
            av_frame_get_buffer: Option<unsafe extern "C" fn(*mut AvFrame, c_int) -> c_int>,
            av_frame_make_writable: Option<unsafe extern "C" fn(*mut AvFrame) -> c_int>,
            av_frame_unref: unsafe extern "C" fn(*mut AvFrame),
            av_frame_free: unsafe extern "C" fn(*mut *mut AvFrame),
            av_frame_get_side_data:
                Option<unsafe extern "C" fn(*const AvFrame, c_int) -> *const AvFrameSideData>,
            av_opt_set: Option<
                unsafe extern "C" fn(*mut c_void, *const c_char, *const c_char, c_int) -> c_int,
            >,
            av_opt_set_int:
                Option<unsafe extern "C" fn(*mut c_void, *const c_char, i64, c_int) -> c_int>,
            av_opt_set_q: Option<
                unsafe extern "C" fn(*mut c_void, *const c_char, AvRational, c_int) -> c_int,
            >,
            av_malloc: unsafe extern "C" fn(usize) -> *mut c_void,
            av_freep: unsafe extern "C" fn(*mut c_void),
            av_dict_get: unsafe extern "C" fn(
                *const c_void,
                *const c_char,
                *const c_void,
                c_int,
            ) -> *const AvDictionaryEntry,
            av_channel_layout_default: unsafe extern "C" fn(*mut AvChannelLayout, c_int),
            av_channel_layout_uninit: unsafe extern "C" fn(*mut AvChannelLayout),

            sws_get_context: unsafe extern "C" fn(
                c_int,
                c_int,
                c_int,
                c_int,
                c_int,
                c_int,
                c_int,
                *mut c_void,
                *mut c_void,
                *const f64,
            ) -> *mut c_void,
            sws_get_coefficients: unsafe extern "C" fn(c_int) -> *const c_int,
            sws_set_colorspace_details: unsafe extern "C" fn(
                *mut c_void,
                *const c_int,
                c_int,
                *const c_int,
                c_int,
                c_int,
                c_int,
                c_int,
            ) -> c_int,
            sws_scale: unsafe extern "C" fn(
                *mut c_void,
                *const *const u8,
                *const c_int,
                c_int,
                c_int,
                *const *mut u8,
                *const c_int,
            ) -> c_int,
            sws_free_context: unsafe extern "C" fn(*mut c_void),

            swr_alloc_set_opts2: unsafe extern "C" fn(
                *mut *mut c_void,
                *const AvChannelLayout,
                c_int,
                c_int,
                *const AvChannelLayout,
                c_int,
                c_int,
                c_int,
                *mut c_void,
            ) -> c_int,
            swr_init: unsafe extern "C" fn(*mut c_void) -> c_int,
            swr_get_out_samples: unsafe extern "C" fn(*mut c_void, c_int) -> c_int,
            swr_convert: unsafe extern "C" fn(
                *mut c_void,
                *mut *mut u8,
                c_int,
                *const *const u8,
                c_int,
            ) -> c_int,
            swr_free: unsafe extern "C" fn(*mut *mut c_void),

            pix_fmt_bgra: c_int,
            pix_fmt_yuv420p: c_int,
            pix_fmt_nv12: c_int,
            pix_fmt_yuva420p: c_int,
            pix_fmt_yuv420p10le: c_int,
            pix_fmt_p010le: c_int,
            sample_fmt_flt: c_int,
            sample_fmt_fltp: c_int,
            vaapi: Option<VaapiApi>,
        }

        unsafe fn load_sym<T>(library: *mut c_void, name: &std::ffi::CStr) -> Option<T> {
            // safety: caller matches T to the C function signature exported by library
            unsafe {
                let sym = dlsym(library, name.as_ptr());
                (!sym.is_null()).then(|| std::mem::transmute_copy(&sym))
            }
        }

        pub(in crate::video) fn available() -> bool {
            api().is_ok()
        }

        fn api() -> Result<&'static Ffmpeg, String> {
            static API: OnceLock<Option<Ffmpeg>> = OnceLock::new();
            API.get_or_init(|| {
                // safety: shared libraries stay resident for the process lifetime and major
                // versions are checked before matching any struct ABI or function signature
                unsafe {
                    let avutil = dlopen(c"libavutil.so.59".as_ptr(), RTLD_NOW);
                    let avcodec = dlopen(c"libavcodec.so.61".as_ptr(), RTLD_NOW);
                    let avformat = dlopen(c"libavformat.so.61".as_ptr(), RTLD_NOW);
                    let swscale = dlopen(c"libswscale.so.8".as_ptr(), RTLD_NOW);
                    let swresample = dlopen(c"libswresample.so.5".as_ptr(), RTLD_NOW);
                    if [avutil, avcodec, avformat, swscale, swresample]
                        .iter()
                        .any(|lib| lib.is_null())
                    {
                        return None;
                    }
                    let avutil_version: unsafe extern "C" fn() -> c_uint =
                        load_sym(avutil, c"avutil_version")?;
                    let avcodec_version: unsafe extern "C" fn() -> c_uint =
                        load_sym(avcodec, c"avcodec_version")?;
                    let avformat_version: unsafe extern "C" fn() -> c_uint =
                        load_sym(avformat, c"avformat_version")?;
                    let swscale_version: unsafe extern "C" fn() -> c_uint =
                        load_sym(swscale, c"swscale_version")?;
                    let swresample_version: unsafe extern "C" fn() -> c_uint =
                        load_sym(swresample, c"swresample_version")?;
                    if (avutil_version() >> 16) != AVUTIL_MAJOR
                        || (avcodec_version() >> 16) != AVCODEC_MAJOR
                        || (avformat_version() >> 16) != AVFORMAT_MAJOR
                        || (swscale_version() >> 16) != SWSCALE_MAJOR
                        || (swresample_version() >> 16) != SWRESAMPLE_MAJOR
                    {
                        return None;
                    }
                    let av_log_set_level: unsafe extern "C" fn(c_int) =
                        load_sym(avutil, c"av_log_set_level")?;
                    av_log_set_level(AV_LOG_QUIET);

                    let av_get_pix_fmt: unsafe extern "C" fn(*const c_char) -> c_int =
                        load_sym(avutil, c"av_get_pix_fmt")?;
                    let av_get_sample_fmt: unsafe extern "C" fn(*const c_char) -> c_int =
                        load_sym(avutil, c"av_get_sample_fmt")?;
                    let pix_fmt_bgra = av_get_pix_fmt(c"bgra".as_ptr());
                    let pix_fmt_yuv420p = av_get_pix_fmt(c"yuv420p".as_ptr());
                    let pix_fmt_nv12 = av_get_pix_fmt(c"nv12".as_ptr());
                    let pix_fmt_yuva420p = av_get_pix_fmt(c"yuva420p".as_ptr());
                    let pix_fmt_yuv420p10le = av_get_pix_fmt(c"yuv420p10le".as_ptr());
                    let pix_fmt_p010le = av_get_pix_fmt(c"p010le".as_ptr());
                    let pix_fmt_vaapi = av_get_pix_fmt(c"vaapi".as_ptr());
                    let sample_fmt_flt = av_get_sample_fmt(c"flt".as_ptr());
                    let sample_fmt_fltp = av_get_sample_fmt(c"fltp".as_ptr());
                    if pix_fmt_bgra < 0 || sample_fmt_flt < 0 {
                        return None;
                    }

                    // resolve optional va-api hwcontext symbols and verify hw_device_ctx offset via av_opt_find
                    let vaapi = (|| -> Option<VaapiApi> {
                        let av_hwdevice_find_type_by_name: unsafe extern "C" fn(
                            *const c_char,
                        )
                            -> c_int = load_sym(avutil, c"av_hwdevice_find_type_by_name")?;
                        let av_hwdevice_ctx_create = load_sym(avutil, c"av_hwdevice_ctx_create")?;
                        let av_hwframe_transfer_data =
                            load_sym(avutil, c"av_hwframe_transfer_data")?;
                        let av_buffer_ref = load_sym(avutil, c"av_buffer_ref")?;
                        let av_buffer_unref = load_sym(avutil, c"av_buffer_unref")?;
                        let avcodec_get_hw_config = load_sym(avcodec, c"avcodec_get_hw_config")?;
                        let avcodec_get_class: unsafe extern "C" fn() -> *const c_void =
                            load_sym(avcodec, c"avcodec_get_class")?;
                        let av_opt_find: unsafe extern "C" fn(
                            *mut c_void,
                            *const c_char,
                            *const c_char,
                            c_int,
                            c_int,
                        )
                            -> *const AvOptionHead = load_sym(avutil, c"av_opt_find")?;
                        let vaapi_device_type = av_hwdevice_find_type_by_name(c"vaapi".as_ptr());
                        if vaapi_device_type <= 0 || pix_fmt_vaapi < 0 {
                            return None;
                        }
                        let mut cls = avcodec_get_class();
                        if cls.is_null() {
                            return None;
                        }
                        let hwaccel_opt = av_opt_find(
                            (&raw mut cls).cast(),
                            c"hwaccel_flags".as_ptr(),
                            std::ptr::null(),
                            0,
                            0,
                        );
                        let extra_opt = av_opt_find(
                            (&raw mut cls).cast(),
                            c"extra_hw_frames".as_ptr(),
                            std::ptr::null(),
                            0,
                            0,
                        );
                        if hwaccel_opt.is_null() || extra_opt.is_null() {
                            return None;
                        }
                        let hwaccel_off = (*hwaccel_opt).offset;
                        let extra_off = (*extra_opt).offset;
                        // in libavcodec 61, hw_frames_ctx and hw_device_ctx immediately precede hwaccel_flags
                        if hwaccel_off < 16 || hwaccel_off % 8 != 0 || extra_off != hwaccel_off + 4
                        {
                            return None;
                        }
                        Some(VaapiApi {
                            av_hwdevice_ctx_create,
                            av_hwframe_transfer_data,
                            av_buffer_ref,
                            av_buffer_unref,
                            avcodec_get_hw_config,
                            vaapi_device_type,
                            pix_fmt_vaapi,
                            hw_device_ctx_offset: (hwaccel_off - 8) as usize,
                        })
                    })();

                    Some(Ffmpeg {
                        avformat_alloc_context: load_sym(avformat, c"avformat_alloc_context")?,
                        avformat_open_input: load_sym(avformat, c"avformat_open_input")?,
                        avformat_find_stream_info: load_sym(
                            avformat,
                            c"avformat_find_stream_info",
                        )?,
                        av_find_best_stream: load_sym(avformat, c"av_find_best_stream")?,
                        av_read_frame: load_sym(avformat, c"av_read_frame")?,
                        av_seek_frame: load_sym(avformat, c"av_seek_frame")?,
                        avformat_close_input: load_sym(avformat, c"avformat_close_input")?,
                        av_guess_sample_aspect_ratio: load_sym(
                            avformat,
                            c"av_guess_sample_aspect_ratio",
                        )?,
                        avio_alloc_context: load_sym(avformat, c"avio_alloc_context")?,
                        avio_context_free: load_sym(avformat, c"avio_context_free")?,

                        avcodec_find_decoder_by_name: load_sym(
                            avcodec,
                            c"avcodec_find_decoder_by_name",
                        )?,
                        avcodec_find_encoder_by_name: load_sym(
                            avcodec,
                            c"avcodec_find_encoder_by_name",
                        ),
                        avcodec_get_name: load_sym(avcodec, c"avcodec_get_name")?,
                        avcodec_alloc_context3: load_sym(avcodec, c"avcodec_alloc_context3")?,
                        avcodec_parameters_alloc: load_sym(avcodec, c"avcodec_parameters_alloc"),
                        avcodec_parameters_free: load_sym(avcodec, c"avcodec_parameters_free"),
                        avcodec_parameters_to_context: load_sym(
                            avcodec,
                            c"avcodec_parameters_to_context",
                        )?,
                        avcodec_parameters_from_context: load_sym(
                            avcodec,
                            c"avcodec_parameters_from_context",
                        ),
                        avcodec_open2: load_sym(avcodec, c"avcodec_open2")?,
                        avcodec_flush_buffers: load_sym(avcodec, c"avcodec_flush_buffers")?,
                        avcodec_send_packet: load_sym(avcodec, c"avcodec_send_packet")?,
                        avcodec_receive_frame: load_sym(avcodec, c"avcodec_receive_frame")?,
                        avcodec_send_frame: load_sym(avcodec, c"avcodec_send_frame"),
                        avcodec_receive_packet: load_sym(avcodec, c"avcodec_receive_packet"),
                        avcodec_free_context: load_sym(avcodec, c"avcodec_free_context")?,
                        av_packet_alloc: load_sym(avcodec, c"av_packet_alloc")?,
                        av_new_packet: load_sym(avcodec, c"av_new_packet"),
                        av_packet_unref: load_sym(avcodec, c"av_packet_unref")?,
                        av_packet_free: load_sym(avcodec, c"av_packet_free")?,

                        av_frame_alloc: load_sym(avutil, c"av_frame_alloc")?,
                        av_frame_get_buffer: load_sym(avutil, c"av_frame_get_buffer"),
                        av_frame_make_writable: load_sym(avutil, c"av_frame_make_writable"),
                        av_frame_unref: load_sym(avutil, c"av_frame_unref")?,
                        av_frame_free: load_sym(avutil, c"av_frame_free")?,
                        av_frame_get_side_data: load_sym(avutil, c"av_frame_get_side_data"),
                        av_opt_set: load_sym(avutil, c"av_opt_set"),
                        av_opt_set_int: load_sym(avutil, c"av_opt_set_int"),
                        av_opt_set_q: load_sym(avutil, c"av_opt_set_q"),
                        av_malloc: load_sym(avutil, c"av_malloc")?,
                        av_freep: load_sym(avutil, c"av_freep")?,
                        av_dict_get: load_sym(avutil, c"av_dict_get")?,
                        av_channel_layout_default: load_sym(avutil, c"av_channel_layout_default")?,
                        av_channel_layout_uninit: load_sym(avutil, c"av_channel_layout_uninit")?,

                        sws_get_context: load_sym(swscale, c"sws_getContext")?,
                        sws_get_coefficients: load_sym(swscale, c"sws_getCoefficients")?,
                        sws_set_colorspace_details: load_sym(swscale, c"sws_setColorspaceDetails")?,
                        sws_scale: load_sym(swscale, c"sws_scale")?,
                        sws_free_context: load_sym(swscale, c"sws_freeContext")?,

                        swr_alloc_set_opts2: load_sym(swresample, c"swr_alloc_set_opts2")?,
                        swr_init: load_sym(swresample, c"swr_init")?,
                        swr_get_out_samples: load_sym(swresample, c"swr_get_out_samples")?,
                        swr_convert: load_sym(swresample, c"swr_convert")?,
                        swr_free: load_sym(swresample, c"swr_free")?,

                        pix_fmt_bgra,
                        pix_fmt_yuv420p,
                        pix_fmt_nv12,
                        pix_fmt_yuva420p,
                        pix_fmt_yuv420p10le,
                        pix_fmt_p010le,
                        sample_fmt_flt,
                        sample_fmt_fltp,
                        vaapi,
                    })
                }
            })
            .as_ref()
            .ok_or_else(|| "ffmpeg libraries are not installed".to_string())
        }

        fn libva_runtime_present() -> bool {
            static LOADED: OnceLock<bool> = OnceLock::new();
            *LOADED.get_or_init(|| {
                // safety: dlopen probes optional libva shared objects without unloading them
                unsafe {
                    !dlopen(c"libva.so.2".as_ptr(), RTLD_NOW).is_null()
                        && !dlopen(c"libva-drm.so.2".as_ptr(), RTLD_NOW).is_null()
                }
            })
        }

        // returns /dev/dri/renderD<n> entries sorted numerically so renderD128 precedes renderD1000
        pub(in crate::video) fn enumerate_render_nodes_in(dir: &std::path::Path) -> Vec<String> {
            let Ok(entries) = std::fs::read_dir(dir) else {
                return Vec::new();
            };
            let mut nodes: Vec<(u32, String)> = entries
                .filter_map(|entry| {
                    let path = entry.ok()?.path();
                    let name = path.file_name()?.to_str()?;
                    let suffix = name.strip_prefix("renderD")?;
                    if suffix.is_empty() || !suffix.bytes().all(|b| b.is_ascii_digit()) {
                        return None;
                    }
                    let number = suffix.parse::<u32>().ok()?;
                    Some((number, path.to_string_lossy().into_owned()))
                })
                .collect();
            nodes.sort_by(|a, b| a.0.cmp(&b.0).then_with(|| a.1.cmp(&b.1)));
            nodes.into_iter().map(|(_, path)| path).collect()
        }

        pub(in crate::video) fn select_vaapi_candidates(
            device_override: Option<&str>,
            env_override: Option<&str>,
            enumerated: &[String],
        ) -> Vec<String> {
            if let Some(explicit) = device_override.map(str::trim).filter(|s| !s.is_empty()) {
                return vec![explicit.to_string()];
            }
            if let Some(explicit) = env_override.map(str::trim).filter(|s| !s.is_empty()) {
                return vec![explicit.to_string()];
            }
            enumerated.to_vec()
        }

        fn candidate_render_nodes(device_override: Option<&str>) -> Vec<String> {
            let env_override = std::env::var("CERI_VAAPI_DEVICE").ok();
            let enumerated = if device_override.is_some()
                || env_override
                    .as_deref()
                    .is_some_and(|s| !s.trim().is_empty())
            {
                Vec::new()
            } else {
                enumerate_render_nodes_in(std::path::Path::new("/dev/dri"))
            };
            select_vaapi_candidates(device_override, env_override.as_deref(), &enumerated)
        }

        struct VaapiDeviceCreated {
            node: Option<String>,
            ctx: *mut c_void,
        }

        struct VaapiDeviceErr {
            node: Option<String>,
            status: c_int,
        }

        unsafe fn create_vaapi_hwdevice(
            vaapi: &VaapiApi,
            candidates: &[String],
        ) -> Result<VaapiDeviceCreated, VaapiDeviceErr> {
            let mut last_err = -1;
            let mut last_node = None;
            if candidates.is_empty() {
                let mut hw_ctx = std::ptr::null_mut();
                // safety: hw_ctx is an out-pointer owned by caller on success
                let status = unsafe {
                    (vaapi.av_hwdevice_ctx_create)(
                        &mut hw_ctx,
                        vaapi.vaapi_device_type,
                        std::ptr::null(),
                        std::ptr::null_mut(),
                        0,
                    )
                };
                if status == 0 && !hw_ctx.is_null() {
                    return Ok(VaapiDeviceCreated {
                        node: None,
                        ctx: hw_ctx,
                    });
                }
                return Err(VaapiDeviceErr { node: None, status });
            }
            for node in candidates {
                let Ok(c_node) = CString::new(node.as_str()) else {
                    last_node = Some(node.clone());
                    last_err = -22;
                    continue;
                };
                let mut hw_ctx = std::ptr::null_mut();
                // safety: hw_ctx is an out-pointer owned by caller on success
                let status = unsafe {
                    (vaapi.av_hwdevice_ctx_create)(
                        &mut hw_ctx,
                        vaapi.vaapi_device_type,
                        c_node.as_ptr(),
                        std::ptr::null_mut(),
                        0,
                    )
                };
                if status == 0 && !hw_ctx.is_null() {
                    return Ok(VaapiDeviceCreated {
                        node: Some(node.clone()),
                        ctx: hw_ctx,
                    });
                }
                last_node = Some(node.clone());
                last_err = status;
            }
            Err(VaapiDeviceErr {
                node: last_node,
                status: last_err,
            })
        }

        pub(in crate::video) fn probe_vaapi_device(device_override: Option<&str>) -> VaapiProbe {
            let libva_loaded = libva_runtime_present();
            let candidates = candidate_render_nodes(device_override);
            let default_node = candidates.first().cloned();
            let Ok(ff) = api() else {
                return VaapiProbe {
                    libva_loaded,
                    ffmpeg_vaapi_type: None,
                    hw_device_ctx_offset: None,
                    render_node: default_node,
                    device_ready: false,
                    detail: "ffmpeg libraries are not installed".to_string(),
                };
            };
            let Some(vaapi) = ff.vaapi.as_ref() else {
                return VaapiProbe {
                    libva_loaded,
                    ffmpeg_vaapi_type: None,
                    hw_device_ctx_offset: None,
                    render_node: default_node,
                    device_ready: false,
                    detail: "ffmpeg va-api hwcontext symbols are unavailable".to_string(),
                };
            };
            // safety: create_vaapi_hwdevice returns an owned hw_ctx released immediately below
            let (render_node, device_ready, detail) =
                match unsafe { create_vaapi_hwdevice(vaapi, &candidates) } {
                    Ok(mut created) => {
                        unsafe { (vaapi.av_buffer_unref)(&mut created.ctx) };
                        (
                            created.node,
                            true,
                            "va-api hardware device ready".to_string(),
                        )
                    }
                    Err(err) => (
                        err.node.or(default_node),
                        false,
                        format!("va-api device unavailable (averror {})", err.status),
                    ),
                };
            VaapiProbe {
                libva_loaded,
                ffmpeg_vaapi_type: Some(vaapi.vaapi_device_type),
                hw_device_ctx_offset: Some(vaapi.hw_device_ctx_offset),
                render_node,
                device_ready,
                detail,
            }
        }

        pub(in crate::video) fn probe_vaapi() -> VaapiProbe {
            probe_vaapi_device(None)
        }

        fn vaapi_available() -> bool {
            static AVAILABLE: OnceLock<bool> = OnceLock::new();
            *AVAILABLE.get_or_init(|| {
                if std::env::var_os("CERI_DISABLE_VAAPI").is_some() {
                    return false;
                }
                probe_vaapi().device_ready
            })
        }

        unsafe fn codec_supports_vaapi(ff: &Ffmpeg, decoder: *const c_void) -> bool {
            let Some(vaapi) = ff.vaapi.as_ref() else {
                return false;
            };
            for index in 0..64 {
                // safety: avcodec_get_hw_config returns static descriptors or null past end
                let cfg = unsafe { (vaapi.avcodec_get_hw_config)(decoder, index) };
                if cfg.is_null() {
                    break;
                }
                // safety: cfg is non-null and matches avcodec hw config layout
                let hw = unsafe { &*cfg };
                if hw.device_type == vaapi.vaapi_device_type
                    && hw.pix_fmt == vaapi.pix_fmt_vaapi
                    && (hw.methods & AV_CODEC_HW_CONFIG_METHOD_HW_DEVICE_CTX) != 0
                {
                    return true;
                }
            }
            false
        }

        pub(super) fn codec_capability_matrix() -> CodecCapabilityMatrix {
            static MATRIX: OnceLock<CodecCapabilityMatrix> = OnceLock::new();
            *MATRIX.get_or_init(|| {
                let Ok(ff) = api() else {
                    return CodecCapabilityMatrix::default();
                };
                let vaapi_ready = vaapi_available();
                let find_first = |names: &[&std::ffi::CStr]| -> *const c_void {
                    for name in names {
                        // safety: name is static nul-terminated and avcodec_find_decoder_by_name returns static ptr
                        let ptr = unsafe { (ff.avcodec_find_decoder_by_name)(name.as_ptr()) };
                        if !ptr.is_null() {
                            return ptr;
                        }
                    }
                    std::ptr::null()
                };
                let video_detail = |sw_names: &[&std::ffi::CStr], hw_names: &[&std::ffi::CStr]| {
                    let sw_ptr = find_first(sw_names);
                    let hw_vaapi = vaapi_ready
                        && ((!sw_ptr.is_null() && unsafe { codec_supports_vaapi(ff, sw_ptr) })
                            || !find_first(hw_names).is_null());
                    CodecCapabilityDetail {
                        software: !sw_ptr.is_null(),
                        hardware: hw_vaapi,
                    }
                };
                let audio_detail = |names: &[&std::ffi::CStr]| CodecCapabilityDetail {
                    software: !find_first(names).is_null(),
                    hardware: false,
                };
                CodecCapabilityMatrix {
                    h264: video_detail(&[c"h264", c"libopenh264"], &[c"h264_vaapi"]),
                    hevc: video_detail(&[c"hevc"], &[c"hevc_vaapi"]),
                    vp8: video_detail(&[c"vp8", c"libvpx"], &[c"vp8_vaapi"]),
                    vorbis: audio_detail(&[c"vorbis", c"libvorbis"]),
                    vp9: video_detail(&[c"vp9", c"libvpx-vp9"], &[c"vp9_vaapi"]),
                    av1: video_detail(&[c"av1", c"libdav1d", c"libaom-av1"], &[c"av1_vaapi"]),
                    opus: audio_detail(&[c"opus", c"libopus"]),
                    aac: audio_detail(&[c"aac", c"aac_fixed", c"libfdk_aac"]),
                }
            })
        }

        pub(super) struct PacketDecoder {
            ff: &'static Ffmpeg,
            codec_ctx: *mut c_void,
            packet: *mut AvPacket,
            frame: *mut AvFrame,
            sws: *mut c_void,
            sws_key: Option<(c_int, c_int, c_int, c_int, c_int)>,
            avcc: Option<AvccConfig>,
        }

        // safety: packet decoder owns private ffmpeg contexts and runs exclusively on one decode worker
        unsafe impl Send for PacketDecoder {}

        impl Drop for PacketDecoder {
            fn drop(&mut self) {
                // safety: every pointer was allocated by self.ff and is freed at most once on drop
                unsafe {
                    if !self.sws.is_null() {
                        (self.ff.sws_free_context)(self.sws);
                    }
                    if !self.frame.is_null() {
                        (self.ff.av_frame_free)(&mut self.frame);
                    }
                    if !self.packet.is_null() {
                        (self.ff.av_packet_free)(&mut self.packet);
                    }
                    if !self.codec_ctx.is_null() {
                        (self.ff.avcodec_free_context)(&mut self.codec_ctx);
                    }
                }
            }
        }

        pub(super) fn open_video_decoder(
            config: &VideoDecoderConfig,
        ) -> Result<Box<dyn VideoPacketDecoder>, String> {
            let codec = MediaCodec::from_rfc6381(&config.codec)
                .filter(|codec| codec.is_video())
                .ok_or_else(|| format!("unsupported video codec: {}", config.codec))?;
            let ff = api()?;
            if ff.av_new_packet.is_none() {
                return Err("libavcodec av_new_packet symbol is unavailable".to_string());
            }
            let names: &[&std::ffi::CStr] = match codec {
                MediaCodec::H264 => &[c"h264", c"libopenh264"],
                MediaCodec::Hevc => &[c"hevc"],
                MediaCodec::Vp8 => &[c"vp8", c"libvpx"],
                MediaCodec::Vp9 => &[c"vp9", c"libvpx-vp9"],
                MediaCodec::Av1 => &[c"av1", c"libdav1d", c"libaom-av1"],
                _ => unreachable!(),
            };
            let decoder = names
                .iter()
                .find_map(|name| {
                    // safety: static c string passed to avcodec_find_decoder_by_name
                    let ptr = unsafe { (ff.avcodec_find_decoder_by_name)(name.as_ptr()) };
                    (!ptr.is_null()).then_some(ptr)
                })
                .ok_or_else(|| format!("ffmpeg has no decoder for {codec:?}"))?;
            let avcc = if codec == MediaCodec::H264 {
                match config.description.as_deref() {
                    Some(desc) if !desc.is_empty() && !annexb::has_start_code(desc) => {
                        Some(annexb::parse_avcc(desc)?)
                    }
                    _ => None,
                }
            } else {
                None
            };
            // safety: allocates and opens a private libavcodec context, packet, and frame
            unsafe {
                let codec_ctx = (ff.avcodec_alloc_context3)(decoder);
                if codec_ctx.is_null() {
                    return Err("avcodec_alloc_context3 failed".to_string());
                }
                let opened = (ff.avcodec_open2)(codec_ctx, decoder, std::ptr::null_mut());
                if opened < 0 {
                    let mut ctx = codec_ctx;
                    (ff.avcodec_free_context)(&mut ctx);
                    return Err(format!("avcodec_open2 failed ({opened})"));
                }
                let packet = (ff.av_packet_alloc)();
                let frame = (ff.av_frame_alloc)();
                if packet.is_null() || frame.is_null() {
                    let mut pkt = packet;
                    let mut frm = frame;
                    let mut ctx = codec_ctx;
                    if !pkt.is_null() {
                        (ff.av_packet_free)(&mut pkt);
                    }
                    if !frm.is_null() {
                        (ff.av_frame_free)(&mut frm);
                    }
                    (ff.avcodec_free_context)(&mut ctx);
                    return Err("failed to allocate ffmpeg packet or frame".to_string());
                }
                Ok(Box::new(PacketDecoder {
                    ff,
                    codec_ctx,
                    packet,
                    frame,
                    sws: std::ptr::null_mut(),
                    sws_key: None,
                    avcc,
                }))
            }
        }

        impl PacketDecoder {
            fn drain_frames(
                &mut self,
                fallback_ts: i64,
                fallback_duration: Option<u64>,
                out: &mut Vec<DecodedVideoFrame>,
            ) -> Result<(), String> {
                const MAX_DRAIN: usize = 256;
                let ff = self.ff;
                for _ in 0..MAX_DRAIN {
                    // safety: self.codec_ctx and self.frame are valid live libavcodec/libavutil objects
                    let recv = unsafe { (ff.avcodec_receive_frame)(self.codec_ctx, self.frame) };
                    if recv == AVERROR_EAGAIN || recv == AVERROR_EOF {
                        break;
                    }
                    if recv < 0 {
                        return Err(format!("avcodec_receive_frame failed ({recv})"));
                    }
                    let converted = self.convert_current_frame(fallback_ts, fallback_duration);
                    // safety: unref releases frame buffers before next receive or error exit
                    unsafe {
                        (ff.av_frame_unref)(self.frame);
                    }
                    out.push(converted?);
                }
                Ok(())
            }

            fn convert_current_frame(
                &mut self,
                fallback_ts: i64,
                fallback_duration: Option<u64>,
            ) -> Result<DecodedVideoFrame, String> {
                let ff = self.ff;
                // safety: self.frame holds a freshly decoded frame from avcodec_receive_frame
                unsafe {
                    let frame = self.frame;
                    let src_w = (*frame).width;
                    let src_h = (*frame).height;
                    let src_fmt = (*frame).format;
                    if src_w <= 0 || src_h <= 0 || src_fmt < 0 {
                        return Err(
                            "ffmpeg packet decoder produced invalid frame dimensions".to_string()
                        );
                    }
                    let (w, h) = (src_w as u32, src_h as u32);
                    if w > MAX_VIDEO_SIDE || h > MAX_VIDEO_SIDE {
                        return Err(format!("decoded frame {w}x{h} exceeds host bounds"));
                    }
                    let pixels = (w as usize)
                        .checked_mul(h as usize)
                        .ok_or_else(|| "decoded frame dimensions overflowed".to_string())?;
                    if pixels > MAX_VIDEO_PIXELS {
                        return Err(format!(
                            "decoded frame pixel count {pixels} exceeds host bounds"
                        ));
                    }
                    let ts_us = if (*frame).pts != AV_NOPTS_VALUE {
                        (*frame).pts
                    } else if (*frame).best_effort_timestamp != AV_NOPTS_VALUE {
                        (*frame).best_effort_timestamp
                    } else {
                        fallback_ts
                    };

                    if ff.pix_fmt_nv12 >= 0
                        && src_fmt == ff.pix_fmt_nv12
                        && (w & 1 == 0)
                        && (h & 1 == 0)
                        && !(*frame).data[0].is_null()
                        && !(*frame).data[1].is_null()
                        && (*frame).linesize[0] > 0
                        && (*frame).linesize[0] == (*frame).linesize[1]
                    {
                        let pitch = (*frame).linesize[0] as usize;
                        let y_plane =
                            std::slice::from_raw_parts((*frame).data[0], pitch * h as usize);
                        let uv_plane =
                            std::slice::from_raw_parts((*frame).data[1], pitch * (h as usize / 2));
                        let (kr, kb) = match (*frame).colorspace {
                            AV_COL_SPC_BT470BG | AV_COL_SPC_SMPTE170M => (0.299, 0.114),
                            AV_COL_SPC_BT709 => (0.2126, 0.0722),
                            AV_COL_SPC_BT2020_NCL | AV_COL_SPC_BT2020_CL => (0.2627, 0.0593),
                            _ if h >= 720 => (0.2126, 0.0722),
                            _ => (0.299, 0.114),
                        };
                        let studio = (*frame).color_range != AV_COL_RANGE_JPEG;
                        let picture = Area {
                            left: 0,
                            top: 0,
                            width: w,
                            height: h,
                        };
                        let rows = ycbcr_rows(kr, kb, studio, picture, (w, h));
                        if let Ok(bgra) = unpack_nv12(
                            y_plane,
                            uv_plane,
                            pitch,
                            (w, h),
                            picture,
                            CpuUnpack::from_rows(rows),
                        ) {
                            return Ok(DecodedVideoFrame {
                                timestamp_us: ts_us,
                                duration_us: fallback_duration,
                                frame: VideoFrame {
                                    time: ts_us as f64 / 1_000_000.0,
                                    width: w,
                                    height: h,
                                    bgra,
                                    surface: None,
                                },
                            });
                        }
                    }

                    let sws_cs = match (*frame).colorspace {
                        AV_COL_SPC_BT709 => SWS_CS_ITU709,
                        AV_COL_SPC_FCC => SWS_CS_FCC,
                        AV_COL_SPC_BT470BG | AV_COL_SPC_SMPTE170M => SWS_CS_ITU601,
                        AV_COL_SPC_SMPTE240M => SWS_CS_SMPTE240M,
                        AV_COL_SPC_BT2020_NCL | AV_COL_SPC_BT2020_CL => SWS_CS_BT2020,
                        _ if h >= 720 => SWS_CS_ITU709,
                        _ => SWS_CS_ITU601,
                    };
                    let src_range = c_int::from((*frame).color_range == AV_COL_RANGE_JPEG);
                    let key = (src_w, src_h, src_fmt, sws_cs, src_range);
                    if self.sws.is_null() || self.sws_key != Some(key) {
                        if !self.sws.is_null() {
                            (ff.sws_free_context)(self.sws);
                            self.sws = std::ptr::null_mut();
                        }
                        self.sws = (ff.sws_get_context)(
                            src_w,
                            src_h,
                            src_fmt,
                            src_w,
                            src_h,
                            ff.pix_fmt_bgra,
                            SWS_BILINEAR,
                            std::ptr::null_mut(),
                            std::ptr::null_mut(),
                            std::ptr::null(),
                        );
                        if self.sws.is_null() {
                            return Err("libswscale could not create packet scaler".to_string());
                        }
                        let inv_table = (ff.sws_get_coefficients)(sws_cs);
                        let dst_table = (ff.sws_get_coefficients)(SWS_CS_ITU709);
                        if !inv_table.is_null() && !dst_table.is_null() {
                            let _ = (ff.sws_set_colorspace_details)(
                                self.sws,
                                inv_table,
                                src_range,
                                dst_table,
                                1,
                                0,
                                1 << 16,
                                1 << 16,
                            );
                        }
                        self.sws_key = Some(key);
                    }
                    let row_bytes = w as usize * 4;
                    let byte_len = row_bytes
                        .checked_mul(h as usize)
                        .ok_or_else(|| "bgra buffer size overflowed".to_string())?;
                    let mut bgra = vec![0u8; byte_len];
                    let src_ptrs: [*const u8; 8] = (*frame).data.map(|p| p.cast_const());
                    let dst_ptrs: [*mut u8; 4] = [
                        bgra.as_mut_ptr(),
                        std::ptr::null_mut(),
                        std::ptr::null_mut(),
                        std::ptr::null_mut(),
                    ];
                    let dst_linesizes: [c_int; 4] = [row_bytes as c_int, 0, 0, 0];
                    let scaled = (ff.sws_scale)(
                        self.sws,
                        src_ptrs.as_ptr(),
                        (*frame).linesize.as_ptr(),
                        0,
                        src_h,
                        dst_ptrs.as_ptr(),
                        dst_linesizes.as_ptr(),
                    );
                    if scaled <= 0 {
                        return Err("sws_scale produced no rows".to_string());
                    }
                    Ok(DecodedVideoFrame {
                        timestamp_us: ts_us,
                        duration_us: fallback_duration,
                        frame: VideoFrame {
                            time: ts_us as f64 / 1_000_000.0,
                            width: w,
                            height: h,
                            bgra,
                            surface: None,
                        },
                    })
                }
            }
        }

        impl VideoPacketDecoder for PacketDecoder {
            fn decode(
                &mut self,
                chunk: &EncodedVideoChunk,
            ) -> Result<Vec<DecodedVideoFrame>, String> {
                let payload = annexb::to_annexb(
                    &chunk.data,
                    self.avcc.as_ref(),
                    chunk.kind == EncodedChunkKind::Key,
                )?;
                let len = c_int::try_from(payload.len())
                    .map_err(|_| "encoded chunk length exceeds c_int".to_string())?;
                let new_packet = self
                    .ff
                    .av_new_packet
                    .ok_or_else(|| "av_new_packet unavailable".to_string())?;
                // safety: allocates refcounted padded packet buffer, copies bytes, sends, then unrefs
                let send = unsafe {
                    (self.ff.av_packet_unref)(self.packet);
                    let alloc_rc = new_packet(self.packet, len);
                    if alloc_rc < 0 {
                        return Err(format!("av_new_packet failed ({alloc_rc})"));
                    }
                    std::ptr::copy_nonoverlapping(
                        payload.as_ptr(),
                        (*self.packet).data,
                        payload.len(),
                    );
                    (*self.packet).pts = chunk.timestamp_us;
                    (*self.packet).dts = chunk.timestamp_us;
                    (*self.packet).duration = chunk.duration_us.unwrap_or(0) as i64;
                    (*self.packet).flags = c_int::from(chunk.kind == EncodedChunkKind::Key);
                    let rc = (self.ff.avcodec_send_packet)(self.codec_ctx, self.packet);
                    (self.ff.av_packet_unref)(self.packet);
                    rc
                };
                if send < 0 && send != AVERROR_EAGAIN {
                    return Err(format!("avcodec_send_packet failed ({send})"));
                }
                let mut frames = Vec::new();
                self.drain_frames(chunk.timestamp_us, chunk.duration_us, &mut frames)?;
                Ok(frames)
            }

            fn flush(&mut self) -> Result<Vec<DecodedVideoFrame>, String> {
                // safety: null packet signals drain to libavcodec; flush resets decoder for next keyframe
                let send =
                    unsafe { (self.ff.avcodec_send_packet)(self.codec_ctx, std::ptr::null()) };
                if send < 0 && send != AVERROR_EOF {
                    return Err(format!("avcodec_send_packet flush failed ({send})"));
                }
                let mut frames = Vec::new();
                self.drain_frames(0, None, &mut frames)?;
                unsafe {
                    (self.ff.avcodec_flush_buffers)(self.codec_ctx);
                }
                Ok(frames)
            }

            fn reset(&mut self) -> Result<(), String> {
                // safety: clears libavcodec internal picture buffers on the owning worker thread
                unsafe {
                    (self.ff.avcodec_flush_buffers)(self.codec_ctx);
                }
                Ok(())
            }
        }

        pub(super) struct AudioPacketDecoderImpl {
            ff: &'static Ffmpeg,
            codec_ctx: *mut c_void,
            packet: *mut AvPacket,
            frame: *mut AvFrame,
            swr: *mut c_void,
            swr_key: Option<(c_int, c_int, c_int)>,
            sample_rate: u32,
            channels: u32,
            next_timestamp_us: i64,
        }

        // safety: audio packet decoder owns private ffmpeg contexts on one decode worker thread
        unsafe impl Send for AudioPacketDecoderImpl {}

        impl Drop for AudioPacketDecoderImpl {
            fn drop(&mut self) {
                // safety: every pointer was allocated by self.ff and is freed once on drop
                unsafe {
                    if !self.swr.is_null() {
                        (self.ff.swr_free)(&mut self.swr);
                    }
                    if !self.frame.is_null() {
                        (self.ff.av_frame_free)(&mut self.frame);
                    }
                    if !self.packet.is_null() {
                        (self.ff.av_packet_free)(&mut self.packet);
                    }
                    if !self.codec_ctx.is_null() {
                        (self.ff.avcodec_free_context)(&mut self.codec_ctx);
                    }
                }
            }
        }

        pub(super) fn open_audio_decoder(
            config: &AudioDecoderConfig,
        ) -> Result<Box<dyn AudioPacketDecoder>, String> {
            const AV_INPUT_BUFFER_PADDING_SIZE: usize = 64;
            if config.sample_rate == 0
                || config.number_of_channels == 0
                || config.number_of_channels as c_int > MAX_AUDIO_CHANNELS
            {
                return Err(format!(
                    "invalid audio decoder format {} Hz / {} ch",
                    config.sample_rate, config.number_of_channels
                ));
            }
            let codec = MediaCodec::from_rfc6381(&config.codec)
                .filter(|codec| codec.is_audio())
                .ok_or_else(|| format!("unsupported audio codec: {}", config.codec))?;
            let ff = api()?;
            let _ = ff
                .av_new_packet
                .ok_or_else(|| "libavcodec av_new_packet symbol is unavailable".to_string())?;
            let par_alloc = ff.avcodec_parameters_alloc.ok_or_else(|| {
                "libavcodec avcodec_parameters_alloc symbol is unavailable".to_string()
            })?;
            let par_free = ff.avcodec_parameters_free.ok_or_else(|| {
                "libavcodec avcodec_parameters_free symbol is unavailable".to_string()
            })?;
            let names: &[&std::ffi::CStr] = match codec {
                MediaCodec::Opus => &[c"opus", c"libopus"],
                MediaCodec::Vorbis => &[c"vorbis", c"libvorbis"],
                MediaCodec::Aac => &[c"aac", c"aac_fixed", c"libfdk_aac"],
                _ => unreachable!(),
            };
            let decoder = names
                .iter()
                .find_map(|name| {
                    // safety: static c string passed to avcodec_find_decoder_by_name
                    let ptr = unsafe { (ff.avcodec_find_decoder_by_name)(name.as_ptr()) };
                    (!ptr.is_null()).then_some(ptr)
                })
                .ok_or_else(|| format!("ffmpeg has no audio decoder for {codec:?}"))?;
            let extradata = match codec {
                MediaCodec::Aac => audio_config::aac_specific_config(
                    config.sample_rate,
                    config.number_of_channels,
                    config.description.as_deref(),
                )?,
                MediaCodec::Opus => audio_config::build_opus_head(
                    config.sample_rate,
                    config.number_of_channels,
                    config.description.as_deref(),
                )?,
                MediaCodec::Vorbis => {
                    config.vorbis_headers().ok_or("invalid vorbis headers")?;
                    config.description.as_deref().unwrap().to_vec()
                }
                _ => unreachable!(),
            };
            // safety: allocates and opens a private libavcodec audio context, packet, and frame
            unsafe {
                let codec_ctx = (ff.avcodec_alloc_context3)(decoder);
                if codec_ctx.is_null() {
                    return Err("avcodec_alloc_context3 failed".to_string());
                }
                let mut par = par_alloc();
                if par.is_null() {
                    let mut ctx = codec_ctx;
                    (ff.avcodec_free_context)(&mut ctx);
                    return Err("avcodec_parameters_alloc failed".to_string());
                }
                (*par).codec_type = AVMEDIA_TYPE_AUDIO;
                (*par).sample_rate = config.sample_rate as c_int;
                (ff.av_channel_layout_default)(
                    &mut (*par).ch_layout,
                    config.number_of_channels as c_int,
                );
                if !extradata.is_empty() {
                    let padded = extradata.len() + AV_INPUT_BUFFER_PADDING_SIZE;
                    let buf = (ff.av_malloc)(padded).cast::<u8>();
                    if buf.is_null() {
                        par_free(&mut par);
                        let mut ctx = codec_ctx;
                        (ff.avcodec_free_context)(&mut ctx);
                        return Err("av_malloc failed for audio extradata".to_string());
                    }
                    std::ptr::copy_nonoverlapping(extradata.as_ptr(), buf, extradata.len());
                    std::ptr::write_bytes(
                        buf.add(extradata.len()),
                        0,
                        AV_INPUT_BUFFER_PADDING_SIZE,
                    );
                    (*par).extradata = buf;
                    (*par).extradata_size = extradata.len() as c_int;
                }
                let copied = (ff.avcodec_parameters_to_context)(codec_ctx, par.cast());
                par_free(&mut par);
                if copied < 0 {
                    let mut ctx = codec_ctx;
                    (ff.avcodec_free_context)(&mut ctx);
                    return Err(format!("avcodec_parameters_to_context failed ({copied})"));
                }
                let opened = (ff.avcodec_open2)(codec_ctx, decoder, std::ptr::null_mut());
                if opened < 0 {
                    let mut ctx = codec_ctx;
                    (ff.avcodec_free_context)(&mut ctx);
                    return Err(format!("avcodec_open2 failed for audio ({opened})"));
                }
                let packet = (ff.av_packet_alloc)();
                let frame = (ff.av_frame_alloc)();
                if packet.is_null() || frame.is_null() {
                    let mut pkt = packet;
                    let mut frm = frame;
                    let mut ctx = codec_ctx;
                    if !pkt.is_null() {
                        (ff.av_packet_free)(&mut pkt);
                    }
                    if !frm.is_null() {
                        (ff.av_frame_free)(&mut frm);
                    }
                    (ff.avcodec_free_context)(&mut ctx);
                    return Err("failed to allocate ffmpeg audio packet or frame".to_string());
                }
                Ok(Box::new(AudioPacketDecoderImpl {
                    ff,
                    codec_ctx,
                    packet,
                    frame,
                    swr: std::ptr::null_mut(),
                    swr_key: None,
                    sample_rate: config.sample_rate,
                    channels: config.number_of_channels,
                    next_timestamp_us: 0,
                }))
            }
        }

        impl AudioPacketDecoderImpl {
            fn reset_resampler(&mut self) {
                if !self.swr.is_null() {
                    // safety: self.swr was allocated by swr_alloc_set_opts2 and freed once
                    unsafe { (self.ff.swr_free)(&mut self.swr) };
                }
                self.swr_key = None;
            }

            fn drain_frames(
                &mut self,
                fallback_ts: Option<i64>,
                out: &mut Vec<DecodedAudioData>,
            ) -> Result<(), String> {
                const MAX_DRAIN: usize = 256;
                let ff = self.ff;
                for _ in 0..MAX_DRAIN {
                    // safety: codec_ctx and frame are live owned libavcodec/libavutil objects
                    let recv = unsafe { (ff.avcodec_receive_frame)(self.codec_ctx, self.frame) };
                    if recv == AVERROR_EAGAIN || recv == AVERROR_EOF {
                        break;
                    }
                    if recv < 0 {
                        return Err(format!("avcodec_receive_frame failed for audio ({recv})"));
                    }
                    let converted = self.convert_current_frame(fallback_ts);
                    // safety: releases decoded audio buffers before next receive or error return
                    unsafe {
                        (ff.av_frame_unref)(self.frame);
                    }
                    if let Some(data) = converted? {
                        out.push(data);
                    }
                }
                Ok(())
            }

            fn convert_current_frame(
                &mut self,
                fallback_ts: Option<i64>,
            ) -> Result<Option<DecodedAudioData>, String> {
                let ff = self.ff;
                // safety: self.frame holds a freshly decoded audio frame from avcodec_receive_frame
                unsafe {
                    let frame = self.frame;
                    let nb_samples = (*frame).nb_samples;
                    if nb_samples <= 0 {
                        return Ok(None);
                    }
                    let rate = if (*frame).sample_rate > 0 {
                        (*frame).sample_rate
                    } else {
                        self.sample_rate as c_int
                    };
                    let channels = if (*frame).ch_layout.nb_channels > 0 {
                        (*frame).ch_layout.nb_channels
                    } else {
                        self.channels as c_int
                    };
                    if rate <= 0 || channels <= 0 || channels > MAX_AUDIO_CHANNELS {
                        return Err(
                            "ffmpeg audio packet decoder returned invalid format".to_string()
                        );
                    }
                    if (nb_samples as usize)
                        .checked_mul(channels as usize)
                        .is_none_or(|total| total > MAX_AUDIO_FRAME_SAMPLES)
                    {
                        return Err("ffmpeg decoded audio frame exceeds host bounds".to_string());
                    }
                    let ts_us = if (*frame).pts != AV_NOPTS_VALUE {
                        (*frame).pts
                    } else if (*frame).best_effort_timestamp != AV_NOPTS_VALUE {
                        (*frame).best_effort_timestamp
                    } else {
                        fallback_ts.unwrap_or(self.next_timestamp_us)
                    };
                    let fmt = (*frame).format;
                    let samples = if fmt == ff.sample_fmt_flt {
                        if (*frame).data[0].is_null() {
                            return Err("ffmpeg gave an empty audio buffer".to_string());
                        }
                        let count = nb_samples as usize * channels as usize;
                        let bytes = std::slice::from_raw_parts((*frame).data[0], count * 4);
                        bytes
                            .as_chunks::<4>()
                            .0
                            .iter()
                            .map(|&word| f32::from_le_bytes(word))
                            .collect::<Vec<f32>>()
                    } else {
                        let key = (fmt, rate, channels);
                        if self.swr.is_null() || self.swr_key != Some(key) {
                            self.reset_resampler();
                            let mut layout = (*frame).ch_layout;
                            let mut owned_default = false;
                            if layout.order == 0 {
                                layout = AvChannelLayout::default();
                                (ff.av_channel_layout_default)(&mut layout, channels);
                                owned_default = true;
                            }
                            let set = (ff.swr_alloc_set_opts2)(
                                &mut self.swr,
                                &layout,
                                ff.sample_fmt_flt,
                                rate,
                                &layout,
                                fmt,
                                rate,
                                0,
                                std::ptr::null_mut(),
                            );
                            if owned_default {
                                (ff.av_channel_layout_uninit)(&mut layout);
                            }
                            if set < 0 || self.swr.is_null() {
                                self.reset_resampler();
                                return Err(format!(
                                    "libswresample could not configure packet resampler ({set})"
                                ));
                            }
                            let init = (ff.swr_init)(self.swr);
                            if init < 0 {
                                self.reset_resampler();
                                return Err(format!(
                                    "libswresample could not initialize packet resampler ({init})"
                                ));
                            }
                            self.swr_key = Some(key);
                        }
                        let max_out = (ff.swr_get_out_samples)(self.swr, nb_samples);
                        if max_out < 0 {
                            return Err(format!(
                                "libswresample packet sample estimate failed ({max_out})"
                            ));
                        }
                        let capacity = (max_out as usize).max(nb_samples as usize);
                        let total_floats = capacity
                            .checked_mul(channels as usize)
                            .filter(|&total| total <= MAX_AUDIO_FRAME_SAMPLES)
                            .ok_or_else(|| {
                                "libswresample packet output exceeds host bounds".to_string()
                            })?;
                        let mut out = vec![0.0f32; total_floats];
                        let mut out_ptr = out.as_mut_ptr().cast::<u8>();
                        let converted = (ff.swr_convert)(
                            self.swr,
                            &mut out_ptr,
                            capacity as c_int,
                            (*frame).extended_data.cast(),
                            nb_samples,
                        );
                        if converted < 0 {
                            return Err(format!(
                                "libswresample packet convert failed ({converted})"
                            ));
                        }
                        out.truncate(converted as usize * channels as usize);
                        out
                    };
                    if samples.is_empty() {
                        return Ok(None);
                    }
                    let data = DecodedAudioData::from_interleaved(
                        ts_us,
                        rate as u32,
                        channels as u32,
                        samples,
                    );
                    self.next_timestamp_us = ts_us.saturating_add(data.duration_us as i64);
                    Ok(Some(data))
                }
            }
        }

        impl AudioPacketDecoder for AudioPacketDecoderImpl {
            fn decode(
                &mut self,
                chunk: &EncodedAudioChunk,
            ) -> Result<Vec<DecodedAudioData>, String> {
                if chunk.data.is_empty() {
                    return Err("encoded audio chunk data must not be empty".to_string());
                }
                let len = c_int::try_from(chunk.data.len())
                    .map_err(|_| "encoded audio chunk length exceeds c_int".to_string())?;
                let new_packet = self
                    .ff
                    .av_new_packet
                    .ok_or_else(|| "av_new_packet unavailable".to_string())?;
                // safety: allocates refcounted padded packet buffer, copies bytes, sends, then unrefs
                let send = unsafe {
                    (self.ff.av_packet_unref)(self.packet);
                    let alloc_rc = new_packet(self.packet, len);
                    if alloc_rc < 0 {
                        return Err(format!("av_new_packet failed ({alloc_rc})"));
                    }
                    std::ptr::copy_nonoverlapping(
                        chunk.data.as_ptr(),
                        (*self.packet).data,
                        chunk.data.len(),
                    );
                    (*self.packet).pts = chunk.timestamp_us;
                    (*self.packet).dts = chunk.timestamp_us;
                    (*self.packet).duration = chunk.duration_us.unwrap_or(0) as i64;
                    (*self.packet).flags = c_int::from(chunk.kind == EncodedChunkKind::Key);
                    let rc = (self.ff.avcodec_send_packet)(self.codec_ctx, self.packet);
                    (self.ff.av_packet_unref)(self.packet);
                    rc
                };
                if send < 0 && send != AVERROR_EAGAIN {
                    return Err(format!("avcodec_send_packet failed for audio ({send})"));
                }
                let mut frames = Vec::new();
                self.drain_frames(Some(chunk.timestamp_us), &mut frames)?;
                Ok(frames)
            }

            fn flush(&mut self) -> Result<Vec<DecodedAudioData>, String> {
                // safety: null packet drains remaining audio samples then resets buffers
                let send =
                    unsafe { (self.ff.avcodec_send_packet)(self.codec_ctx, std::ptr::null()) };
                if send < 0 && send != AVERROR_EOF {
                    return Err(format!("avcodec_send_packet audio flush failed ({send})"));
                }
                let mut frames = Vec::new();
                self.drain_frames(None, &mut frames)?;
                unsafe {
                    (self.ff.avcodec_flush_buffers)(self.codec_ctx);
                }
                Ok(frames)
            }

            fn reset(&mut self) -> Result<(), String> {
                self.next_timestamp_us = 0;
                // safety: clears libavcodec internal audio buffers on the owning worker thread
                unsafe {
                    (self.ff.avcodec_flush_buffers)(self.codec_ctx);
                }
                Ok(())
            }
        }

        pub(super) fn encoder_capability_matrix() -> CodecCapabilityMatrix {
            static MATRIX: OnceLock<CodecCapabilityMatrix> = OnceLock::new();
            *MATRIX.get_or_init(|| {
                let Ok(ff) = api() else {
                    return CodecCapabilityMatrix::default();
                };
                let Some(find_encoder) = ff.avcodec_find_encoder_by_name else {
                    return CodecCapabilityMatrix::default();
                };
                if ff.avcodec_send_frame.is_none()
                    || ff.avcodec_receive_packet.is_none()
                    || ff.av_frame_get_buffer.is_none()
                    || ff.avcodec_parameters_alloc.is_none()
                    || ff.avcodec_parameters_free.is_none()
                    || ff.avcodec_parameters_from_context.is_none()
                    || ff.av_opt_set_q.is_none()
                {
                    return CodecCapabilityMatrix::default();
                }
                let vaapi_ready = vaapi_available();
                let has_any = |names: &[&std::ffi::CStr]| -> bool {
                    names.iter().any(|name| {
                        // safety: name is static nul-terminated and avcodec_find_encoder_by_name returns static ptr
                        !unsafe { find_encoder(name.as_ptr()) }.is_null()
                    })
                };
                let video_detail =
                    |sw: &[&std::ffi::CStr], hw: &[&std::ffi::CStr]| CodecCapabilityDetail {
                        software: has_any(sw),
                        hardware: vaapi_ready && has_any(hw),
                    };
                let audio_detail = |sw: &[&std::ffi::CStr]| CodecCapabilityDetail {
                    software: has_any(sw),
                    hardware: false,
                };
                CodecCapabilityMatrix {
                    h264: video_detail(&[c"libx264", c"libopenh264"], &[c"h264_vaapi"]),
                    hevc: video_detail(&[c"libx265"], &[c"hevc_vaapi"]),
                    vp9: video_detail(&[c"libvpx-vp9"], &[c"vp9_vaapi"]),
                    av1: video_detail(&[c"libaom-av1", c"libsvtav1"], &[c"av1_vaapi"]),
                    opus: audio_detail(&[c"libopus", c"opus"]),
                    aac: audio_detail(&[c"aac", c"libfdk_aac"]),
                    ..Default::default()
                }
            })
        }

        const AV_PICTURE_TYPE_NONE: c_int = 0;
        const AV_PICTURE_TYPE_I: c_int = 1;
        const AV_FRAME_FLAG_KEY: c_int = 1 << 1;
        const AV_PKT_FLAG_KEY: c_int = 1;
        const AV_OPT_SEARCH_CHILDREN: c_int = 1;

        pub(super) struct VideoPacketEncoderImpl {
            ff: &'static Ffmpeg,
            config: VideoEncoderConfig,
            codec: MediaCodec,
            codec_ctx: *mut c_void,
            packet: *mut AvPacket,
            frame: *mut AvFrame,
            default_duration_us: u64,
            emitted_config: bool,
            eof_flushed: bool,
        }

        // safety: video packet encoder owns private ffmpeg contexts on one encode worker thread
        unsafe impl Send for VideoPacketEncoderImpl {}

        impl Drop for VideoPacketEncoderImpl {
            fn drop(&mut self) {
                // safety: every pointer was allocated by self.ff and is freed once on drop
                unsafe {
                    if !self.frame.is_null() {
                        (self.ff.av_frame_free)(&mut self.frame);
                    }
                    if !self.packet.is_null() {
                        (self.ff.av_packet_free)(&mut self.packet);
                    }
                    if !self.codec_ctx.is_null() {
                        (self.ff.avcodec_free_context)(&mut self.codec_ctx);
                    }
                }
            }
        }

        fn open_ffmpeg_video_ctx(
            ff: &'static Ffmpeg,
            codec: MediaCodec,
            config: &VideoEncoderConfig,
        ) -> Result<*mut c_void, String> {
            let find_encoder = ff
                .avcodec_find_encoder_by_name
                .ok_or_else(|| "avcodec_find_encoder_by_name unavailable".to_string())?;
            let par_alloc = ff
                .avcodec_parameters_alloc
                .ok_or_else(|| "avcodec_parameters_alloc unavailable".to_string())?;
            let par_free = ff
                .avcodec_parameters_free
                .ok_or_else(|| "avcodec_parameters_free unavailable".to_string())?;
            let opt_set_q = ff
                .av_opt_set_q
                .ok_or_else(|| "av_opt_set_q unavailable".to_string())?;
            if ff.pix_fmt_yuv420p < 0 {
                return Err("ffmpeg yuv420p pixel format unavailable".to_string());
            }
            let names: &[&std::ffi::CStr] = match codec {
                MediaCodec::H264 => &[c"libx264", c"libopenh264"],
                MediaCodec::Hevc => &[c"libx265"],
                MediaCodec::Vp9 => &[c"libvpx-vp9"],
                MediaCodec::Av1 => &[c"libaom-av1", c"libsvtav1"],
                _ => return Err(format!("unsupported video encoder: {codec:?}")),
            };
            let encoder = names
                .iter()
                .find_map(|name| {
                    // safety: static nul-terminated name passed to avcodec_find_encoder_by_name
                    let ptr = unsafe { find_encoder(name.as_ptr()) };
                    (!ptr.is_null()).then_some(ptr)
                })
                .ok_or_else(|| format!("ffmpeg has no video encoder for {codec:?}"))?;
            let fps = config.framerate.unwrap_or(30.0).clamp(1.0, 240.0).round() as c_int;
            let bitrate = config.bitrate.unwrap_or_else(|| {
                (u64::from(config.width) * u64::from(config.height) * 4).clamp(250_000, 8_000_000)
            }) as i64;
            // safety: allocates and configures a private libavcodec video encoder context
            unsafe {
                let ctx = (ff.avcodec_alloc_context3)(encoder);
                if ctx.is_null() {
                    return Err("avcodec_alloc_context3 failed for video encoder".to_string());
                }
                let mut par = par_alloc();
                if par.is_null() {
                    let mut c = ctx;
                    (ff.avcodec_free_context)(&mut c);
                    return Err("avcodec_parameters_alloc failed".to_string());
                }
                (*par).codec_type = AVMEDIA_TYPE_VIDEO;
                (*par).width = config.width as c_int;
                (*par).height = config.height as c_int;
                (*par).format = ff.pix_fmt_yuv420p;
                (*par).bit_rate = bitrate;
                (*par).framerate = AvRational { num: fps, den: 1 };
                let applied = (ff.avcodec_parameters_to_context)(ctx, par.cast());
                par_free(&mut par);
                if applied < 0 {
                    let mut c = ctx;
                    (ff.avcodec_free_context)(&mut c);
                    return Err(format!(
                        "avcodec_parameters_to_context failed for video encoder ({applied})"
                    ));
                }
                let _ = opt_set_q(
                    ctx,
                    c"time_base".as_ptr(),
                    AvRational {
                        num: 1,
                        den: 1_000_000,
                    },
                    0,
                );
                if let Some(opt_set_int) = ff.av_opt_set_int {
                    let _ = opt_set_int(ctx, c"g".as_ptr(), 60, 0);
                }
                if let Some(opt_set) = ff.av_opt_set {
                    let _ = opt_set(
                        ctx,
                        c"preset".as_ptr(),
                        c"ultrafast".as_ptr(),
                        AV_OPT_SEARCH_CHILDREN,
                    );
                    if config.latency_mode_realtime {
                        let _ = opt_set(
                            ctx,
                            c"tune".as_ptr(),
                            c"zerolatency".as_ptr(),
                            AV_OPT_SEARCH_CHILDREN,
                        );
                    }
                }
                let opened = (ff.avcodec_open2)(ctx, encoder, std::ptr::null_mut());
                if opened < 0 {
                    let mut c = ctx;
                    (ff.avcodec_free_context)(&mut c);
                    return Err(format!("avcodec_open2 failed for video encoder ({opened})"));
                }
                Ok(ctx)
            }
        }

        pub(super) fn open_video_encoder(
            config: &VideoEncoderConfig,
        ) -> Result<Box<dyn VideoPacketEncoder>, String> {
            let codec = MediaCodec::from_rfc6381(&config.codec)
                .filter(|codec| codec.is_video())
                .ok_or_else(|| format!("unsupported video encoder codec: {}", config.codec))?;
            let ff = api()?;
            let frame_get_buffer = ff
                .av_frame_get_buffer
                .ok_or_else(|| "av_frame_get_buffer unavailable".to_string())?;
            if ff.avcodec_send_frame.is_none() || ff.avcodec_receive_packet.is_none() {
                return Err("libavcodec send_frame/receive_packet unavailable".to_string());
            }
            let codec_ctx = open_ffmpeg_video_ctx(ff, codec, config)?;
            // safety: allocates packet and reusable yuv420p frame buffer owned by encoder
            unsafe {
                let packet = (ff.av_packet_alloc)();
                let frame = (ff.av_frame_alloc)();
                if packet.is_null() || frame.is_null() {
                    let mut pkt = packet;
                    let mut frm = frame;
                    let mut ctx = codec_ctx;
                    if !pkt.is_null() {
                        (ff.av_packet_free)(&mut pkt);
                    }
                    if !frm.is_null() {
                        (ff.av_frame_free)(&mut frm);
                    }
                    (ff.avcodec_free_context)(&mut ctx);
                    return Err("failed to allocate ffmpeg encoder packet or frame".to_string());
                }
                (*frame).format = ff.pix_fmt_yuv420p;
                (*frame).width = config.width as c_int;
                (*frame).height = config.height as c_int;
                let buf_rc = frame_get_buffer(frame, 0);
                if buf_rc < 0 {
                    let mut pkt = packet;
                    let mut frm = frame;
                    let mut ctx = codec_ctx;
                    (ff.av_packet_free)(&mut pkt);
                    (ff.av_frame_free)(&mut frm);
                    (ff.avcodec_free_context)(&mut ctx);
                    return Err(format!("av_frame_get_buffer failed ({buf_rc})"));
                }
                let fps = config.framerate.unwrap_or(30.0).clamp(1.0, 240.0).round() as u64;
                Ok(Box::new(VideoPacketEncoderImpl {
                    ff,
                    config: config.clone(),
                    codec,
                    codec_ctx,
                    packet,
                    frame,
                    default_duration_us: 1_000_000 / fps.max(1),
                    emitted_config: false,
                    eof_flushed: false,
                }))
            }
        }

        impl VideoPacketEncoderImpl {
            fn drain_packets(
                &mut self,
                fallback_ts: i64,
                out: &mut Vec<EncodedVideoPacket>,
            ) -> Result<(), String> {
                const MAX_DRAIN: usize = 128;
                let recv_pkt = self
                    .ff
                    .avcodec_receive_packet
                    .ok_or_else(|| "avcodec_receive_packet unavailable".to_string())?;
                for _ in 0..MAX_DRAIN {
                    // safety: codec_ctx and packet are live owned libavcodec objects
                    let rc = unsafe { recv_pkt(self.codec_ctx, self.packet) };
                    if rc == AVERROR_EAGAIN || rc == AVERROR_EOF {
                        break;
                    }
                    if rc < 0 {
                        return Err(format!("avcodec_receive_packet failed ({rc})"));
                    }
                    // safety: packet holds freshly encoded bytes until av_packet_unref
                    let (ts_us, dur_us, is_key, payload) = unsafe {
                        let pkt = self.packet;
                        let ts = if (*pkt).pts != AV_NOPTS_VALUE {
                            (*pkt).pts
                        } else {
                            fallback_ts
                        };
                        let dur = ((*pkt).duration > 0).then_some((*pkt).duration as u64);
                        let key = ((*pkt).flags & AV_PKT_FLAG_KEY) != 0;
                        let data = if !(*pkt).data.is_null() && (*pkt).size > 0 {
                            std::slice::from_raw_parts((*pkt).data, (*pkt).size as usize).to_vec()
                        } else {
                            Vec::new()
                        };
                        (self.ff.av_packet_unref)(pkt);
                        (ts, dur, key, data)
                    };
                    if !payload.is_empty() {
                        let decoder_config = if !self.emitted_config {
                            self.emitted_config = true;
                            Some(VideoDecoderConfig {
                                codec: self.config.codec.clone(),
                                coded_width: Some(self.config.width),
                                coded_height: Some(self.config.height),
                                description: None,
                                hardware_acceleration: HardwareAcceleration::NoPreference,
                                optimize_for_latency: true,
                            })
                        } else {
                            None
                        };
                        out.push(EncodedVideoPacket {
                            chunk: EncodedVideoChunk {
                                kind: if is_key {
                                    EncodedChunkKind::Key
                                } else {
                                    EncodedChunkKind::Delta
                                },
                                timestamp_us: ts_us,
                                duration_us: dur_us.or(Some(self.default_duration_us)),
                                data: MediaBytes::from(payload),
                            },
                            decoder_config,
                        });
                    }
                }
                Ok(())
            }
        }

        impl VideoPacketEncoder for VideoPacketEncoderImpl {
            fn encode(
                &mut self,
                frame: &VideoFrame,
                timestamp_us: i64,
                duration_us: Option<u64>,
                options: VideoEncodeOptions,
            ) -> Result<Vec<EncodedVideoPacket>, String> {
                if self.eof_flushed {
                    let fresh = open_ffmpeg_video_ctx(self.ff, self.codec, &self.config)?;
                    // safety: replaces drained encoder context after flush
                    unsafe {
                        (self.ff.avcodec_free_context)(&mut self.codec_ctx);
                    }
                    self.codec_ctx = fresh;
                    self.eof_flushed = false;
                }
                let send_frame = self
                    .ff
                    .avcodec_send_frame
                    .ok_or_else(|| "avcodec_send_frame unavailable".to_string())?;
                let make_writable = self
                    .ff
                    .av_frame_make_writable
                    .ok_or_else(|| "av_frame_make_writable unavailable".to_string())?;
                let (w, h) = (self.config.width as usize, self.config.height as usize);
                // safety: ensures owned frame planes are writable and copies yuv420p rows within linesize
                let rc = unsafe {
                    let wr = make_writable(self.frame);
                    if wr < 0 {
                        return Err(format!("av_frame_make_writable failed ({wr})"));
                    }
                    let y_stride = (*self.frame).linesize[0] as usize;
                    let u_stride = (*self.frame).linesize[1] as usize;
                    let v_stride = (*self.frame).linesize[2] as usize;
                    if (*self.frame).data[0].is_null()
                        || (*self.frame).data[1].is_null()
                        || (*self.frame).data[2].is_null()
                        || y_stride < w
                        || u_stride < w / 2
                        || v_stride < w / 2
                    {
                        return Err("ffmpeg video encoder frame planes are invalid".to_string());
                    }
                    let y_dst = std::slice::from_raw_parts_mut((*self.frame).data[0], y_stride * h);
                    let u_dst =
                        std::slice::from_raw_parts_mut((*self.frame).data[1], u_stride * (h / 2));
                    let v_dst =
                        std::slice::from_raw_parts_mut((*self.frame).data[2], v_stride * (h / 2));
                    yuv_encode::bgra_to_yuv420p_planes(
                        &frame.bgra,
                        w,
                        h,
                        y_dst,
                        y_stride,
                        u_dst,
                        u_stride,
                        v_dst,
                        v_stride,
                    );
                    (*self.frame).pts = timestamp_us;
                    (*self.frame).pict_type = if options.key_frame {
                        AV_PICTURE_TYPE_I
                    } else {
                        AV_PICTURE_TYPE_NONE
                    };
                    (*self.frame).flags = if options.key_frame {
                        AV_FRAME_FLAG_KEY
                    } else {
                        0
                    };
                    let _ = duration_us;
                    send_frame(self.codec_ctx, self.frame)
                };
                if rc < 0 {
                    return Err(format!("avcodec_send_frame failed ({rc})"));
                }
                let mut out = Vec::new();
                self.drain_packets(timestamp_us, &mut out)?;
                Ok(out)
            }

            fn flush(&mut self) -> Result<Vec<EncodedVideoPacket>, String> {
                let send_frame = self
                    .ff
                    .avcodec_send_frame
                    .ok_or_else(|| "avcodec_send_frame unavailable".to_string())?;
                // safety: null frame drains buffered video packets from libavcodec
                let rc = unsafe { send_frame(self.codec_ctx, std::ptr::null()) };
                if rc < 0 && rc != AVERROR_EOF {
                    return Err(format!("avcodec_send_frame flush failed ({rc})"));
                }
                self.eof_flushed = true;
                let mut out = Vec::new();
                self.drain_packets(0, &mut out)?;
                Ok(out)
            }

            fn reset(&mut self) -> Result<(), String> {
                self.emitted_config = false;
                self.eof_flushed = true;
                Ok(())
            }
        }

        pub(super) struct AudioPacketEncoderImpl {
            ff: &'static Ffmpeg,
            config: AudioEncoderConfig,
            codec: MediaCodec,
            codec_ctx: *mut c_void,
            packet: *mut AvPacket,
            frame: *mut AvFrame,
            sample_fmt: c_int,
            frame_size: usize,
            description: Option<MediaBytes>,
            pending: Vec<f32>,
            next_pts_samples: i64,
            emitted_config: bool,
            eof_flushed: bool,
        }

        // safety: audio packet encoder owns private ffmpeg contexts on one encode worker thread
        unsafe impl Send for AudioPacketEncoderImpl {}

        impl Drop for AudioPacketEncoderImpl {
            fn drop(&mut self) {
                // safety: every pointer was allocated by self.ff and is freed once on drop
                unsafe {
                    if !self.frame.is_null() {
                        (self.ff.av_frame_free)(&mut self.frame);
                    }
                    if !self.packet.is_null() {
                        (self.ff.av_packet_free)(&mut self.packet);
                    }
                    if !self.codec_ctx.is_null() {
                        (self.ff.avcodec_free_context)(&mut self.codec_ctx);
                    }
                }
            }
        }

        fn open_ffmpeg_audio_ctx(
            ff: &'static Ffmpeg,
            codec: MediaCodec,
            config: &AudioEncoderConfig,
        ) -> Result<(*mut c_void, c_int, usize, Option<MediaBytes>), String> {
            let find_encoder = ff
                .avcodec_find_encoder_by_name
                .ok_or_else(|| "avcodec_find_encoder_by_name unavailable".to_string())?;
            let par_alloc = ff
                .avcodec_parameters_alloc
                .ok_or_else(|| "avcodec_parameters_alloc unavailable".to_string())?;
            let par_free = ff
                .avcodec_parameters_free
                .ok_or_else(|| "avcodec_parameters_free unavailable".to_string())?;
            let par_from_ctx = ff
                .avcodec_parameters_from_context
                .ok_or_else(|| "avcodec_parameters_from_context unavailable".to_string())?;
            let opt_set_q = ff
                .av_opt_set_q
                .ok_or_else(|| "av_opt_set_q unavailable".to_string())?;
            let (names, sample_fmt): (&[&std::ffi::CStr], c_int) = match codec {
                MediaCodec::Aac => (&[c"aac", c"libfdk_aac"], ff.sample_fmt_fltp),
                MediaCodec::Opus => (&[c"libopus", c"opus"], ff.sample_fmt_flt),
                _ => return Err(format!("unsupported audio encoder: {codec:?}")),
            };
            if sample_fmt < 0 {
                return Err(format!("ffmpeg sample format unavailable for {codec:?}"));
            }
            let encoder = names
                .iter()
                .find_map(|name| {
                    // safety: static nul-terminated name passed to avcodec_find_encoder_by_name
                    let ptr = unsafe { find_encoder(name.as_ptr()) };
                    (!ptr.is_null()).then_some(ptr)
                })
                .ok_or_else(|| format!("ffmpeg has no audio encoder for {codec:?}"))?;
            let bitrate = config.bitrate.unwrap_or(128_000) as i64;
            // safety: allocates and opens a private libavcodec audio encoder context
            unsafe {
                let ctx = (ff.avcodec_alloc_context3)(encoder);
                if ctx.is_null() {
                    return Err("avcodec_alloc_context3 failed for audio encoder".to_string());
                }
                let mut par = par_alloc();
                if par.is_null() {
                    let mut c = ctx;
                    (ff.avcodec_free_context)(&mut c);
                    return Err("avcodec_parameters_alloc failed".to_string());
                }
                (*par).codec_type = AVMEDIA_TYPE_AUDIO;
                (*par).sample_rate = config.sample_rate as c_int;
                (*par).format = sample_fmt;
                (*par).bit_rate = bitrate;
                (ff.av_channel_layout_default)(
                    &mut (*par).ch_layout,
                    config.number_of_channels as c_int,
                );
                let applied = (ff.avcodec_parameters_to_context)(ctx, par.cast());
                par_free(&mut par);
                if applied < 0 {
                    let mut c = ctx;
                    (ff.avcodec_free_context)(&mut c);
                    return Err(format!(
                        "avcodec_parameters_to_context failed for audio encoder ({applied})"
                    ));
                }
                let _ = opt_set_q(
                    ctx,
                    c"time_base".as_ptr(),
                    AvRational {
                        num: 1,
                        den: config.sample_rate as c_int,
                    },
                    0,
                );
                let opened = (ff.avcodec_open2)(ctx, encoder, std::ptr::null_mut());
                if opened < 0 {
                    let mut c = ctx;
                    (ff.avcodec_free_context)(&mut c);
                    return Err(format!("avcodec_open2 failed for audio encoder ({opened})"));
                }
                let mut out_par = par_alloc();
                let mut frame_size = if codec == MediaCodec::Aac { 1024 } else { 960 };
                let mut description = None;
                if !out_par.is_null() {
                    if par_from_ctx(out_par, ctx) >= 0 {
                        if (*out_par).frame_size > 0 {
                            frame_size = (*out_par).frame_size as usize;
                        }
                        if !(*out_par).extradata.is_null() && (*out_par).extradata_size > 0 {
                            let bytes = std::slice::from_raw_parts(
                                (*out_par).extradata,
                                (*out_par).extradata_size as usize,
                            )
                            .to_vec();
                            description = Some(MediaBytes::from(bytes));
                        }
                    }
                    par_free(&mut out_par);
                }
                if description.is_none() {
                    description = match codec {
                        MediaCodec::Aac => audio_config::aac_specific_config(
                            config.sample_rate,
                            config.number_of_channels,
                            None,
                        )
                        .ok()
                        .map(MediaBytes::from),
                        MediaCodec::Opus => audio_config::build_opus_head(
                            config.sample_rate,
                            config.number_of_channels,
                            None,
                        )
                        .ok()
                        .map(MediaBytes::from),
                        _ => None,
                    };
                }
                Ok((ctx, sample_fmt, frame_size, description))
            }
        }

        pub(super) fn open_audio_encoder(
            config: &AudioEncoderConfig,
        ) -> Result<Box<dyn AudioPacketEncoder>, String> {
            let codec = MediaCodec::from_rfc6381(&config.codec)
                .filter(|codec| codec.is_audio())
                .ok_or_else(|| format!("unsupported audio encoder codec: {}", config.codec))?;
            if config.sample_rate == 0
                || config.number_of_channels == 0
                || config.number_of_channels as c_int > MAX_AUDIO_CHANNELS
            {
                return Err(format!(
                    "invalid audio encoder format {} Hz / {} ch",
                    config.sample_rate, config.number_of_channels
                ));
            }
            let ff = api()?;
            let frame_get_buffer = ff
                .av_frame_get_buffer
                .ok_or_else(|| "av_frame_get_buffer unavailable".to_string())?;
            if ff.avcodec_send_frame.is_none() || ff.avcodec_receive_packet.is_none() {
                return Err("libavcodec send_frame/receive_packet unavailable".to_string());
            }
            let (codec_ctx, sample_fmt, frame_size, description) =
                open_ffmpeg_audio_ctx(ff, codec, config)?;
            // safety: allocates packet and reusable audio frame buffer owned by encoder
            unsafe {
                let packet = (ff.av_packet_alloc)();
                let frame = (ff.av_frame_alloc)();
                if packet.is_null() || frame.is_null() {
                    let mut pkt = packet;
                    let mut frm = frame;
                    let mut ctx = codec_ctx;
                    if !pkt.is_null() {
                        (ff.av_packet_free)(&mut pkt);
                    }
                    if !frm.is_null() {
                        (ff.av_frame_free)(&mut frm);
                    }
                    (ff.avcodec_free_context)(&mut ctx);
                    return Err("failed to allocate ffmpeg audio encoder packet/frame".to_string());
                }
                (*frame).format = sample_fmt;
                (*frame).nb_samples = frame_size as c_int;
                (*frame).sample_rate = config.sample_rate as c_int;
                (ff.av_channel_layout_default)(
                    &mut (*frame).ch_layout,
                    config.number_of_channels as c_int,
                );
                let buf_rc = frame_get_buffer(frame, 0);
                if buf_rc < 0 {
                    let mut pkt = packet;
                    let mut frm = frame;
                    let mut ctx = codec_ctx;
                    (ff.av_packet_free)(&mut pkt);
                    (ff.av_frame_free)(&mut frm);
                    (ff.avcodec_free_context)(&mut ctx);
                    return Err(format!("av_frame_get_buffer failed for audio ({buf_rc})"));
                }
                Ok(Box::new(AudioPacketEncoderImpl {
                    ff,
                    config: config.clone(),
                    codec,
                    codec_ctx,
                    packet,
                    frame,
                    sample_fmt,
                    frame_size,
                    description,
                    pending: Vec::new(),
                    next_pts_samples: 0,
                    emitted_config: false,
                    eof_flushed: false,
                }))
            }
        }

        impl AudioPacketEncoderImpl {
            fn drain_packets(&mut self, out: &mut Vec<EncodedAudioPacket>) -> Result<(), String> {
                const MAX_DRAIN: usize = 256;
                let recv_pkt = self
                    .ff
                    .avcodec_receive_packet
                    .ok_or_else(|| "avcodec_receive_packet unavailable".to_string())?;
                let rate = i64::from(self.config.sample_rate.max(1));
                for _ in 0..MAX_DRAIN {
                    // safety: codec_ctx and packet are live owned libavcodec objects
                    let rc = unsafe { recv_pkt(self.codec_ctx, self.packet) };
                    if rc == AVERROR_EAGAIN || rc == AVERROR_EOF {
                        break;
                    }
                    if rc < 0 {
                        return Err(format!("avcodec_receive_packet audio failed ({rc})"));
                    }
                    // safety: packet holds freshly encoded bytes until av_packet_unref
                    let (ts_us, dur_us, payload) = unsafe {
                        let pkt = self.packet;
                        let ts = if (*pkt).pts != AV_NOPTS_VALUE {
                            (*pkt).pts.saturating_mul(1_000_000) / rate
                        } else {
                            self.next_pts_samples.saturating_mul(1_000_000) / rate
                        };
                        let dur = ((*pkt).duration > 0).then_some(
                            ((*pkt).duration as u64).saturating_mul(1_000_000) / rate as u64,
                        );
                        let data = if !(*pkt).data.is_null() && (*pkt).size > 0 {
                            std::slice::from_raw_parts((*pkt).data, (*pkt).size as usize).to_vec()
                        } else {
                            Vec::new()
                        };
                        (self.ff.av_packet_unref)(pkt);
                        (ts, dur, data)
                    };
                    if !payload.is_empty() {
                        let decoder_config = if !self.emitted_config {
                            self.emitted_config = true;
                            Some(AudioDecoderConfig {
                                codec: self.config.codec.clone(),
                                sample_rate: self.config.sample_rate,
                                number_of_channels: self.config.number_of_channels,
                                description: self.description.clone(),
                            })
                        } else {
                            None
                        };
                        out.push(EncodedAudioPacket {
                            chunk: EncodedAudioChunk {
                                kind: EncodedChunkKind::Key,
                                timestamp_us: ts_us,
                                duration_us: dur_us,
                                data: MediaBytes::from(payload),
                            },
                            decoder_config,
                        });
                    }
                }
                Ok(())
            }

            fn send_interleaved_block(
                &mut self,
                interleaved: &[f32],
                out: &mut Vec<EncodedAudioPacket>,
            ) -> Result<(), String> {
                let send_frame = self
                    .ff
                    .avcodec_send_frame
                    .ok_or_else(|| "avcodec_send_frame unavailable".to_string())?;
                let make_writable = self
                    .ff
                    .av_frame_make_writable
                    .ok_or_else(|| "av_frame_make_writable unavailable".to_string())?;
                let channels = self.config.number_of_channels as usize;
                let frames = self.frame_size;
                // safety: ensures owned audio frame planes are writable and copies float samples
                let rc = unsafe {
                    let wr = make_writable(self.frame);
                    if wr < 0 {
                        return Err(format!("av_frame_make_writable failed for audio ({wr})"));
                    }
                    (*self.frame).nb_samples = frames as c_int;
                    (*self.frame).pts = self.next_pts_samples;
                    if self.sample_fmt == self.ff.sample_fmt_fltp {
                        let planes = (*self.frame).extended_data;
                        if planes.is_null() {
                            return Err(
                                "ffmpeg planar audio frame has null extended_data".to_string()
                            );
                        }
                        for ch in 0..channels {
                            let plane = *planes.add(ch);
                            if plane.is_null() {
                                return Err("ffmpeg planar audio plane is null".to_string());
                            }
                            let dst = std::slice::from_raw_parts_mut(plane.cast::<f32>(), frames);
                            for (i, slot) in dst.iter_mut().enumerate() {
                                *slot = interleaved.get(i * channels + ch).copied().unwrap_or(0.0);
                            }
                        }
                    } else {
                        let dst_ptr = (*self.frame).data[0];
                        if dst_ptr.is_null() {
                            return Err("ffmpeg interleaved audio frame plane is null".to_string());
                        }
                        let dst = std::slice::from_raw_parts_mut(
                            dst_ptr.cast::<f32>(),
                            frames * channels,
                        );
                        let copy_len = dst.len().min(interleaved.len());
                        dst[..copy_len].copy_from_slice(&interleaved[..copy_len]);
                        dst[copy_len..].fill(0.0);
                    }
                    self.next_pts_samples = self.next_pts_samples.saturating_add(frames as i64);
                    send_frame(self.codec_ctx, self.frame)
                };
                if rc < 0 {
                    return Err(format!("avcodec_send_frame failed for audio ({rc})"));
                }
                self.drain_packets(out)
            }
        }

        impl AudioPacketEncoder for AudioPacketEncoderImpl {
            fn encode(
                &mut self,
                audio: &DecodedAudioData,
            ) -> Result<Vec<EncodedAudioPacket>, String> {
                if self.eof_flushed {
                    let (fresh_ctx, _, _, _) =
                        open_ffmpeg_audio_ctx(self.ff, self.codec, &self.config)?;
                    // safety: replaces drained encoder context after flush
                    unsafe {
                        (self.ff.avcodec_free_context)(&mut self.codec_ctx);
                    }
                    self.codec_ctx = fresh_ctx;
                    self.eof_flushed = false;
                }
                if self.pending.is_empty() && !self.emitted_config {
                    let rate = i64::from(self.config.sample_rate.max(1));
                    self.next_pts_samples = audio.timestamp_us.saturating_mul(rate) / 1_000_000;
                }
                let interleaved = audio_config::to_interleaved_f32(audio);
                self.pending.extend_from_slice(&interleaved);
                let block_len = self.frame_size * self.config.number_of_channels as usize;
                let mut out = Vec::new();
                let mut cursor = 0usize;
                while cursor + block_len <= self.pending.len() {
                    let block = self.pending[cursor..cursor + block_len].to_vec();
                    self.send_interleaved_block(&block, &mut out)?;
                    cursor += block_len;
                }
                if cursor > 0 {
                    self.pending.drain(..cursor);
                }
                Ok(out)
            }

            fn flush(&mut self) -> Result<Vec<EncodedAudioPacket>, String> {
                let mut out = Vec::new();
                if !self.pending.is_empty() {
                    let block_len = self.frame_size * self.config.number_of_channels as usize;
                    let mut tail = std::mem::take(&mut self.pending);
                    tail.resize(block_len, 0.0);
                    self.send_interleaved_block(&tail, &mut out)?;
                }
                let send_frame = self
                    .ff
                    .avcodec_send_frame
                    .ok_or_else(|| "avcodec_send_frame unavailable".to_string())?;
                // safety: null frame drains remaining audio packets from libavcodec
                let rc = unsafe { send_frame(self.codec_ctx, std::ptr::null()) };
                if rc < 0 && rc != AVERROR_EOF {
                    return Err(format!("avcodec_send_frame audio flush failed ({rc})"));
                }
                self.eof_flushed = true;
                self.drain_packets(&mut out)?;
                Ok(out)
            }

            fn reset(&mut self) -> Result<(), String> {
                self.pending.clear();
                self.next_pts_samples = 0;
                self.emitted_config = false;
                self.eof_flushed = true;
                Ok(())
            }
        }

        #[cfg(test)]
        pub(in crate::video) fn decoder_name_supports_vaapi(name: &str) -> bool {
            let Ok(ff) = api() else {
                return false;
            };
            let Ok(c_name) = CString::new(name) else {
                return false;
            };
            // safety: c_name is null-terminated and avcodec_find_decoder_by_name returns static codec
            unsafe {
                let decoder = (ff.avcodec_find_decoder_by_name)(c_name.as_ptr());
                !decoder.is_null() && codec_supports_vaapi(ff, decoder)
            }
        }

        struct MemoryIo {
            body: MediaBytes,
            pos: usize,
        }

        unsafe extern "C" fn read_memory(
            opaque: *mut c_void,
            buf: *mut u8,
            buf_size: c_int,
        ) -> c_int {
            if opaque.is_null() || buf.is_null() || buf_size <= 0 {
                return AVERROR_EOF;
            }
            // safety: opaque points to a live MemoryIo kept alive until after avformat_close_input
            let state = unsafe { &mut *opaque.cast::<MemoryIo>() };
            let remaining = state.body.len().saturating_sub(state.pos);
            if remaining == 0 {
                return AVERROR_EOF;
            }
            let take = remaining.min(buf_size as usize);
            // safety: buf has capacity buf_size >= take and does not alias state.body
            unsafe {
                std::ptr::copy_nonoverlapping(state.body.as_ptr().add(state.pos), buf, take);
            }
            state.pos += take;
            take as c_int
        }

        unsafe extern "C" fn seek_memory(opaque: *mut c_void, offset: i64, whence: c_int) -> i64 {
            if opaque.is_null() {
                return AVERROR_EINVAL;
            }
            // safety: opaque points to a live MemoryIo kept alive until after avformat_close_input
            let state = unsafe { &mut *opaque.cast::<MemoryIo>() };
            if whence & AVSEEK_SIZE != 0 {
                return state.body.len() as i64;
            }
            let base = match whence & !AVSEEK_FORCE {
                SEEK_SET => 0i64,
                SEEK_CUR => state.pos as i64,
                SEEK_END => state.body.len() as i64,
                _ => return AVERROR_EINVAL,
            };
            let Some(next) = base.checked_add(offset) else {
                return AVERROR_EINVAL;
            };
            if next < 0 || next as usize > state.body.len() {
                return AVERROR_EINVAL;
            }
            state.pos = next as usize;
            next
        }

        struct Demuxer {
            ff: &'static Ffmpeg,
            fmt: *mut AvFormatContext,
            avio: *mut AvIoContext,
            io_box: *mut MemoryIo,
            codec: *mut c_void,
            packet: *mut AvPacket,
            frame: *mut AvFrame,
            stream_index: c_int,
            time_base: AvRational,
            duration: f64,
            eof: bool,
            draining: bool,
            using_vaapi: bool,
            recovering_seek: bool,
        }

        // safety: each Demuxer owns its ffmpeg contexts exclusively on one engine decode thread
        unsafe impl Send for Demuxer {}

        impl Demuxer {
            fn open(
                source: &MediaSource,
                media_type: c_int,
                try_vaapi: bool,
            ) -> Result<Option<Self>, String> {
                let ff = api()?;
                let mut demux = Self {
                    ff,
                    fmt: std::ptr::null_mut(),
                    avio: std::ptr::null_mut(),
                    io_box: std::ptr::null_mut(),
                    codec: std::ptr::null_mut(),
                    packet: std::ptr::null_mut(),
                    frame: std::ptr::null_mut(),
                    stream_index: -1,
                    time_base: AvRational { num: 1, den: 1 },
                    duration: f64::NAN,
                    eof: false,
                    draining: false,
                    using_vaapi: false,
                    recovering_seek: false,
                };
                // safety: all ffmpeg pointers are null-checked and released in Drop
                unsafe {
                    match source {
                        MediaSource::File(path) => {
                            let c_path = CString::new(path.as_os_str().as_encoded_bytes())
                                .map_err(|_| "the media path holds a nul byte".to_string())?;
                            let status = (ff.avformat_open_input)(
                                &mut demux.fmt,
                                c_path.as_ptr(),
                                std::ptr::null(),
                                std::ptr::null_mut(),
                            );
                            if status < 0 || demux.fmt.is_null() {
                                return Err(format!("ffmpeg could not open media ({status})"));
                            }
                        }
                        MediaSource::Remote { .. } => {
                            return Err("the source has not settled".to_string());
                        }
                        MediaSource::Bytes { body, .. } => {
                            demux.fmt = (ff.avformat_alloc_context)();
                            if demux.fmt.is_null() {
                                return Err("ffmpeg could not allocate format context".to_string());
                            }
                            let buf = (ff.av_malloc)(AVIO_BUF_SIZE).cast::<u8>();
                            if buf.is_null() {
                                return Err("ffmpeg could not allocate io buffer".to_string());
                            }
                            let io_box = Box::into_raw(Box::new(MemoryIo {
                                body: body.clone(),
                                pos: 0,
                            }));
                            let avio = (ff.avio_alloc_context)(
                                buf,
                                AVIO_BUF_SIZE as c_int,
                                0,
                                io_box.cast(),
                                Some(read_memory),
                                std::ptr::null(),
                                Some(seek_memory),
                            );
                            if avio.is_null() {
                                let mut raw_buf = buf;
                                (ff.av_freep)((&raw mut raw_buf).cast());
                                drop(Box::from_raw(io_box));
                                return Err("ffmpeg could not allocate avio context".to_string());
                            }
                            demux.avio = avio;
                            demux.io_box = io_box;
                            (*demux.fmt).pb = avio;
                            let status = (ff.avformat_open_input)(
                                &mut demux.fmt,
                                std::ptr::null(),
                                std::ptr::null(),
                                std::ptr::null_mut(),
                            );
                            if status < 0 || demux.fmt.is_null() {
                                return Err(format!(
                                    "ffmpeg could not open memory media ({status})"
                                ));
                            }
                        }
                    }

                    let info_status =
                        (ff.avformat_find_stream_info)(demux.fmt, std::ptr::null_mut());
                    if info_status < 0 {
                        return Err(format!(
                            "ffmpeg could not probe stream info ({info_status})"
                        ));
                    }

                    let mut decoder = std::ptr::null();
                    let index =
                        (ff.av_find_best_stream)(demux.fmt, media_type, -1, -1, &mut decoder, 0);
                    if index == AVERROR_STREAM_NOT_FOUND {
                        return Ok(None);
                    }
                    if index < 0 || decoder.is_null() {
                        return Err(
                            "the media has no matching stream ffmpeg can decode".to_string()
                        );
                    }
                    let nb_streams = (*demux.fmt).nb_streams;
                    if (index as c_uint) >= nb_streams || (*demux.fmt).streams.is_null() {
                        return Err("ffmpeg returned an out-of-range stream index".to_string());
                    }
                    let stream = *(*demux.fmt).streams.add(index as usize);
                    if stream.is_null() || (*stream).codecpar.is_null() {
                        return Err("ffmpeg stream had missing codec parameters".to_string());
                    }

                    demux.stream_index = index;
                    demux.time_base = (*stream).time_base;
                    demux.duration = stream_duration(demux.fmt, stream);

                    // native vp8/vp9 decoders drop matroska alpha side data; prefer libvpx when alpha_mode=1
                    let mut has_alpha_mode = false;
                    if media_type == AVMEDIA_TYPE_VIDEO && !(*stream).metadata.is_null() {
                        let alpha_tag = (ff.av_dict_get)(
                            (*stream).metadata,
                            c"alpha_mode".as_ptr(),
                            std::ptr::null(),
                            0,
                        );
                        has_alpha_mode = !alpha_tag.is_null()
                            && !(*alpha_tag).value.is_null()
                            && std::ffi::CStr::from_ptr((*alpha_tag).value).to_bytes() == b"1";
                        if has_alpha_mode {
                            let codec_id =
                                (*(*stream).codecpar.cast::<AvCodecParametersHead>()).codec_id;
                            let name_ptr = (ff.avcodec_get_name)(codec_id);
                            let override_name = if !name_ptr.is_null() {
                                match std::ffi::CStr::from_ptr(name_ptr).to_bytes() {
                                    b"vp9" => Some(c"libvpx-vp9"),
                                    b"vp8" => Some(c"libvpx"),
                                    _ => None,
                                }
                            } else {
                                None
                            };
                            if let Some(name) = override_name {
                                let alt = (ff.avcodec_find_decoder_by_name)(name.as_ptr());
                                if !alt.is_null() {
                                    decoder = alt;
                                }
                            }
                        }
                    }

                    // try optional va-api hwdevice decode first and fall back cleanly to software
                    let mut opened_hw = false;
                    if try_vaapi
                        && media_type == AVMEDIA_TYPE_VIDEO
                        && !has_alpha_mode
                        && vaapi_available()
                        && codec_supports_vaapi(ff, decoder)
                        && let Some(vaapi) = ff.vaapi.as_ref()
                    {
                        let candidates = candidate_render_nodes(None);
                        if let Ok(mut created) = create_vaapi_hwdevice(vaapi, &candidates) {
                            let hw_dev = created.ctx;
                            let hw_codec = (ff.avcodec_alloc_context3)(decoder);
                            if !hw_codec.is_null() {
                                let copied = (ff.avcodec_parameters_to_context)(
                                    hw_codec,
                                    (*stream).codecpar,
                                );
                                let ref_dev = if copied >= 0 {
                                    (vaapi.av_buffer_ref)(hw_dev)
                                } else {
                                    std::ptr::null_mut()
                                };
                                if !ref_dev.is_null() {
                                    // safety: hw_device_ctx_offset was verified from av_opt_find
                                    let slot = hw_codec
                                        .cast::<u8>()
                                        .add(vaapi.hw_device_ctx_offset)
                                        .cast::<*mut c_void>();
                                    *slot = ref_dev;
                                    if (ff.avcodec_open2)(hw_codec, decoder, std::ptr::null_mut())
                                        >= 0
                                    {
                                        demux.codec = hw_codec;
                                        demux.using_vaapi = true;
                                        opened_hw = true;
                                    }
                                }
                                if !opened_hw {
                                    let mut to_free = hw_codec;
                                    (ff.avcodec_free_context)(&mut to_free);
                                }
                            }
                            (vaapi.av_buffer_unref)(&mut created.ctx);
                        }
                    }

                    if !opened_hw {
                        demux.codec = (ff.avcodec_alloc_context3)(decoder);
                        if demux.codec.is_null() {
                            return Err("ffmpeg could not allocate codec context".to_string());
                        }
                        let copy =
                            (ff.avcodec_parameters_to_context)(demux.codec, (*stream).codecpar);
                        if copy < 0 {
                            return Err(format!("ffmpeg could not copy codec parameters ({copy})"));
                        }
                        let opened = (ff.avcodec_open2)(demux.codec, decoder, std::ptr::null_mut());
                        if opened < 0 {
                            return Err(format!("ffmpeg could not open decoder ({opened})"));
                        }
                    }

                    demux.packet = (ff.av_packet_alloc)();
                    demux.frame = (ff.av_frame_alloc)();
                    if demux.packet.is_null() || demux.frame.is_null() {
                        return Err("ffmpeg could not allocate packet or frame".to_string());
                    }
                }
                Ok(Some(demux))
            }

            fn stream(&self) -> *mut AvStream {
                // safety: stream_index was bounds-checked against nb_streams during open
                unsafe { *(*self.fmt).streams.add(self.stream_index as usize) }
            }

            fn seek(&mut self, seconds: f64) -> Result<(), String> {
                let seconds = if seconds.is_finite() {
                    seconds.max(0.0)
                } else {
                    0.0
                };
                // safety: fmt, stream, and codec are valid for the lifetime of Demuxer
                unsafe {
                    let stream = self.stream();
                    let start = (*stream).start_time;
                    let start_offset = if start != AV_NOPTS_VALUE && start > 0 {
                        start
                    } else {
                        0
                    };
                    let target = if self.time_base.num > 0 && self.time_base.den > 0 {
                        let ticks = (seconds * f64::from(self.time_base.den)
                            / f64::from(self.time_base.num))
                        .round()
                        .clamp(0.0, (i64::MAX / 2) as f64)
                            as i64;
                        ticks.saturating_add(start_offset)
                    } else {
                        (seconds * AV_TIME_BASE)
                            .round()
                            .clamp(0.0, (i64::MAX / 2) as f64) as i64
                    };
                    let mut status = (self.ff.av_seek_frame)(
                        self.fmt,
                        self.stream_index,
                        target,
                        AVSEEK_FLAG_BACKWARD,
                    );
                    if status < 0 {
                        let fallback = (seconds * AV_TIME_BASE)
                            .round()
                            .clamp(0.0, (i64::MAX / 2) as f64)
                            as i64;
                        status =
                            (self.ff.av_seek_frame)(self.fmt, -1, fallback, AVSEEK_FLAG_BACKWARD);
                    }
                    if status < 0 {
                        if self.duration.is_finite() && seconds >= self.duration {
                            (self.ff.avcodec_flush_buffers)(self.codec);
                            self.eof = true;
                            self.draining = true;
                            self.recovering_seek = false;
                            return Ok(());
                        }
                        if seconds > 0.0 {
                            status = (self.ff.av_seek_frame)(
                                self.fmt,
                                self.stream_index,
                                start_offset,
                                AVSEEK_FLAG_BACKWARD,
                            );
                            if status < 0 {
                                status =
                                    (self.ff.av_seek_frame)(self.fmt, -1, 0, AVSEEK_FLAG_BACKWARD);
                            }
                        }
                        if status < 0 {
                            return Err(format!("ffmpeg could not seek ({status})"));
                        }
                    }
                    (self.ff.avcodec_flush_buffers)(self.codec);
                }
                self.eof = false;
                self.draining = false;
                self.recovering_seek = true;
                Ok(())
            }

            // decodes the next non-discarded frame into self.frame; returns Ok(false) on EOF
            fn next_raw_frame(&mut self) -> Result<bool, String> {
                if self.eof {
                    return Ok(false);
                }
                let ff = self.ff;
                let mut discarded = 0usize;
                let mut consecutive_errors = 0usize;
                let mut packets_scanned = 0usize;
                // safety: codec, fmt, packet, and frame are live until Drop
                unsafe {
                    loop {
                        (ff.av_frame_unref)(self.frame);
                        let received = (ff.avcodec_receive_frame)(self.codec, self.frame);
                        if received == 0 {
                            let flags = (*self.frame).flags;
                            if (flags & AV_FRAME_FLAG_DISCARD) != 0
                                || (self.recovering_seek && (flags & AV_FRAME_FLAG_CORRUPT) != 0)
                            {
                                discarded += 1;
                                if discarded > MAX_DISCARDED_FRAMES_PER_CALL {
                                    return Err("ffmpeg exceeded discarded frame limit".to_string());
                                }
                                continue;
                            }
                            self.recovering_seek = false;
                            return Ok(true);
                        }
                        if received == AVERROR_EOF {
                            self.eof = true;
                            return Ok(false);
                        }
                        if received != AVERROR_EAGAIN {
                            consecutive_errors += 1;
                            if consecutive_errors > MAX_DECODE_ERRORS_CONSECUTIVE {
                                return Err(format!("ffmpeg decode failed ({received})"));
                            }
                            continue;
                        }
                        if self.draining {
                            self.eof = true;
                            return Ok(false);
                        }

                        loop {
                            packets_scanned += 1;
                            if packets_scanned > MAX_DEMUX_PACKETS_PER_FRAME {
                                return Err(
                                    "ffmpeg exceeded packet scan budget without producing a frame"
                                        .to_string(),
                                );
                            }
                            (ff.av_packet_unref)(self.packet);
                            let read = (ff.av_read_frame)(self.fmt, self.packet);
                            if read == AVERROR_EOF {
                                self.draining = true;
                                let flush = (ff.avcodec_send_packet)(self.codec, std::ptr::null());
                                if flush < 0 && flush != AVERROR_EOF {
                                    return Err(format!("ffmpeg drain failed ({flush})"));
                                }
                                break;
                            }
                            if read < 0 {
                                return Err(format!("ffmpeg demux failed ({read})"));
                            }
                            if (*self.packet).stream_index != self.stream_index {
                                continue;
                            }
                            let sent = (ff.avcodec_send_packet)(self.codec, self.packet);
                            (ff.av_packet_unref)(self.packet);
                            if sent < 0 && sent != AVERROR_EAGAIN {
                                consecutive_errors += 1;
                                if consecutive_errors > MAX_DECODE_ERRORS_CONSECUTIVE {
                                    return Err(format!("ffmpeg packet submit failed ({sent})"));
                                }
                                continue;
                            }
                            break;
                        }
                    }
                }
            }

            fn frame_time(&self) -> Option<f64> {
                // safety: self.frame is allocated and valid
                let ts = unsafe {
                    let best = (*self.frame).best_effort_timestamp;
                    if best != AV_NOPTS_VALUE {
                        best
                    } else {
                        (*self.frame).pts
                    }
                };
                if ts == AV_NOPTS_VALUE || self.time_base.den <= 0 || self.time_base.num <= 0 {
                    return None;
                }
                Some(ts as f64 * f64::from(self.time_base.num) / f64::from(self.time_base.den))
            }
        }

        impl Drop for Demuxer {
            fn drop(&mut self) {
                let ff = self.ff;
                // safety: each resource is released in reverse ownership order; custom AVIO
                // sets AVFMT_FLAG_CUSTOM_IO so avformat_close_input leaves self.avio intact
                unsafe {
                    if !self.frame.is_null() {
                        (ff.av_frame_free)(&mut self.frame);
                    }
                    if !self.packet.is_null() {
                        (ff.av_packet_free)(&mut self.packet);
                    }
                    if !self.codec.is_null() {
                        (ff.avcodec_free_context)(&mut self.codec);
                    }
                    if !self.fmt.is_null() {
                        (ff.avformat_close_input)(&mut self.fmt);
                    }
                    if !self.avio.is_null() {
                        (ff.av_freep)((&raw mut (*self.avio).buffer).cast());
                        (ff.avio_context_free)(&mut self.avio);
                    }
                    if !self.io_box.is_null() {
                        drop(Box::from_raw(self.io_box));
                        self.io_box = std::ptr::null_mut();
                    }
                }
            }
        }

        unsafe fn stream_duration(fmt: *mut AvFormatContext, stream: *mut AvStream) -> f64 {
            // safety: fmt and stream are non-null validated contexts
            unsafe {
                let dur = (*stream).duration;
                let tb = (*stream).time_base;
                if dur > 0 && dur != AV_NOPTS_VALUE && tb.num > 0 && tb.den > 0 {
                    return dur as f64 * f64::from(tb.num) / f64::from(tb.den);
                }
                let fmt_dur = (*fmt).duration;
                if fmt_dur > 0 && fmt_dur != AV_NOPTS_VALUE {
                    return fmt_dur as f64 / AV_TIME_BASE;
                }
                f64::NAN
            }
        }

        // resolves mastering or content light level peak luminance from frame side data
        unsafe fn frame_hdr_peak_nits(
            ff: &Ffmpeg,
            primary: *const AvFrame,
            secondary: *const AvFrame,
        ) -> f32 {
            let Some(get_side_data) = ff.av_frame_get_side_data else {
                return DEFAULT_PEAK_NITS;
            };
            let frames = if std::ptr::eq(primary, secondary) {
                [secondary, std::ptr::null()]
            } else {
                [secondary, primary]
            };
            // safety: non-null frame pointers refer to live decoded frames owned by demuxer or video
            unsafe {
                for frame in frames.into_iter().filter(|p| !p.is_null()) {
                    let cll = get_side_data(frame, AV_FRAME_DATA_CONTENT_LIGHT_LEVEL);
                    if !cll.is_null()
                        && !(*cll).data.is_null()
                        && (*cll).size >= size_of::<AvContentLightMetadata>()
                    {
                        let meta =
                            std::ptr::read_unaligned((*cll).data.cast::<AvContentLightMetadata>());
                        if meta.max_cll > 0 {
                            return meta.max_cll as f32;
                        }
                    }
                    let mdcv = get_side_data(frame, AV_FRAME_DATA_MASTERING_DISPLAY_METADATA);
                    if !mdcv.is_null()
                        && !(*mdcv).data.is_null()
                        && (*mdcv).size >= size_of::<AvMasteringDisplayMetadata>()
                    {
                        let meta = std::ptr::read_unaligned(
                            (*mdcv).data.cast::<AvMasteringDisplayMetadata>(),
                        );
                        if meta.has_luminance != 0
                            && meta.max_luminance.num > 0
                            && meta.max_luminance.den > 0
                        {
                            return meta.max_luminance.num as f32 / meta.max_luminance.den as f32;
                        }
                    }
                }
            }
            DEFAULT_PEAK_NITS
        }

        pub(in crate::video) struct Video {
            demux: Demuxer,
            info: MediaInfo,
            sws: *mut c_void,
            sw_frame: *mut AvFrame,
            sws_key: Option<(c_int, c_int, c_int, u32, u32, c_int, c_int)>,
            pending: Option<VideoFrame>,
            last: f64,
        }

        // safety: Video owns its SwsContext and Demuxer exclusively on one decode thread
        unsafe impl Send for Video {}

        impl Video {
            pub(in crate::video) fn open(source: &MediaSource) -> Result<Self, String> {
                match Self::open_mode(source, true) {
                    Ok(reader) => Ok(reader),
                    Err(hw_err) if vaapi_available() => {
                        Self::open_mode(source, false).map_err(|_| hw_err)
                    }
                    Err(err) => Err(err),
                }
            }

            fn open_mode(source: &MediaSource, try_vaapi: bool) -> Result<Self, String> {
                let demux = Demuxer::open(source, AVMEDIA_TYPE_VIDEO, try_vaapi)?
                    .ok_or("the media has no video stream")?;
                let mut reader = Self {
                    info: MediaInfo {
                        duration: demux.duration,
                        width: 0,
                        height: 0,
                    },
                    demux,
                    sws: std::ptr::null_mut(),
                    sw_frame: std::ptr::null_mut(),
                    sws_key: None,
                    pending: None,
                    last: 0.0,
                };
                // probe frame 0 so natural dimensions are settled before info() is queried
                let first = reader
                    .decode_next()?
                    .ok_or_else(|| "the media has no video frames".to_string())?;
                reader.info.width = first.width;
                reader.info.height = first.height;
                reader.pending = Some(first);
                Ok(reader)
            }

            #[cfg(test)]
            pub(in crate::video) fn uses_vaapi(&self) -> bool {
                self.demux.using_vaapi
            }

            fn decode_next(&mut self) -> Result<Option<VideoFrame>, String> {
                if !self.demux.next_raw_frame()? {
                    return Ok(None);
                }
                let ff = self.demux.ff;
                let mut frame = self.demux.frame;
                // safety: demux.frame holds a freshly decoded video picture until the next unref
                unsafe {
                    if let Some(vaapi) = ff.vaapi.as_ref()
                        && (*frame).format == vaapi.pix_fmt_vaapi
                    {
                        if self.sw_frame.is_null() {
                            self.sw_frame = (ff.av_frame_alloc)();
                            if self.sw_frame.is_null() {
                                return Err("ffmpeg could not allocate transfer frame".to_string());
                            }
                        }
                        (ff.av_frame_unref)(self.sw_frame);
                        let transferred = (vaapi.av_hwframe_transfer_data)(self.sw_frame, frame, 0);
                        if transferred < 0 {
                            return Err(format!(
                                "ffmpeg va-api surface transfer failed ({transferred})"
                            ));
                        }
                        if (*self.sw_frame).colorspace == 0 {
                            (*self.sw_frame).colorspace = (*frame).colorspace;
                        }
                        if (*self.sw_frame).color_range == 0 {
                            (*self.sw_frame).color_range = (*frame).color_range;
                        }
                        if matches!((*self.sw_frame).color_trc, 0 | AV_COL_TRC_UNSPECIFIED) {
                            (*self.sw_frame).color_trc = (*frame).color_trc;
                        }
                        if matches!((*self.sw_frame).color_primaries, 0 | AV_COL_PRI_UNSPECIFIED) {
                            (*self.sw_frame).color_primaries = (*frame).color_primaries;
                        }
                        frame = self.sw_frame;
                    }
                    let src_w = (*frame).width;
                    let src_h = (*frame).height;
                    let src_fmt = (*frame).format;
                    if src_w <= 0 || src_h <= 0 {
                        return Err("ffmpeg decoded an empty video frame".to_string());
                    }
                    let sar = (ff.av_guess_sample_aspect_ratio)(
                        self.demux.fmt,
                        self.demux.stream(),
                        frame,
                    );
                    let aspect = if sar.num > 0 && sar.den > 0 {
                        (sar.num as u32, sar.den as u32)
                    } else {
                        (1, 1)
                    };
                    let (dst_w, dst_h) = natural_size(src_w as u32, src_h as u32, aspect);
                    if src_w as u32 > MAX_VIDEO_SIDE
                        || src_h as u32 > MAX_VIDEO_SIDE
                        || dst_w == 0
                        || dst_h == 0
                        || dst_w > MAX_VIDEO_SIDE
                        || dst_h > MAX_VIDEO_SIDE
                    {
                        return Err(format!(
                            "ffmpeg video frame dimensions {dst_w}x{dst_h} exceed host bounds"
                        ));
                    }
                    let pixels = (dst_w as usize)
                        .checked_mul(dst_h as usize)
                        .ok_or_else(|| "ffmpeg video frame dimensions overflowed".to_string())?;
                    if pixels > MAX_VIDEO_PIXELS {
                        return Err(format!(
                            "ffmpeg video frame pixel count {pixels} exceeds host bounds"
                        ));
                    }
                    if let Some(time) = self.demux.frame_time() {
                        self.last = time;
                    }

                    // tone-map hdr10 pq (smpte2084) and hlg (arib-std-b67) frames to sdr srgb bgra
                    let hdr_transfer = match (*frame).color_trc {
                        AV_COL_TRC_SMPTE2084 => Some(HdrTransfer::Pq),
                        AV_COL_TRC_ARIB_STD_B67 => Some(HdrTransfer::Hlg),
                        _ => None,
                    };
                    if let Some(transfer) = hdr_transfer {
                        let (kr, kb) = match (*frame).colorspace {
                            AV_COL_SPC_BT470BG | AV_COL_SPC_SMPTE170M => (0.299, 0.114),
                            AV_COL_SPC_BT709 => (0.2126, 0.0722),
                            // pq/hlg streams default to bt.2020 matrix when unspecified
                            _ => (0.2627, 0.0593),
                        };
                        let spec = HdrSpec {
                            kr,
                            kb,
                            studio: (*frame).color_range != AV_COL_RANGE_JPEG,
                            bt2020_primaries: (*frame).color_primaries != AV_COL_PRI_BT709,
                            transfer,
                            peak_nits: frame_hdr_peak_nits(ff, self.demux.frame, frame),
                        };
                        let (w, h) = (src_w as u32, src_h as u32);
                        let ch = (h as usize).div_ceil(2);
                        let mapped = if ff.pix_fmt_yuv420p10le >= 0
                            && src_fmt == ff.pix_fmt_yuv420p10le
                            && !(*frame).data[0].is_null()
                            && !(*frame).data[1].is_null()
                            && !(*frame).data[2].is_null()
                            && (*frame).linesize[0] > 0
                            && (*frame).linesize[1] > 0
                            && (*frame).linesize[2] > 0
                        {
                            let ys = (*frame).linesize[0] as usize;
                            let us = (*frame).linesize[1] as usize;
                            let vs = (*frame).linesize[2] as usize;
                            let yp = std::slice::from_raw_parts((*frame).data[0], ys * h as usize);
                            let up = std::slice::from_raw_parts((*frame).data[1], us * ch);
                            let vp = std::slice::from_raw_parts((*frame).data[2], vs * ch);
                            Some(unpack_yuv420p10le_hdr(yp, ys, up, us, vp, vs, (w, h), spec))
                        } else if ff.pix_fmt_p010le >= 0
                            && src_fmt == ff.pix_fmt_p010le
                            && !(*frame).data[0].is_null()
                            && !(*frame).data[1].is_null()
                            && (*frame).linesize[0] > 0
                            && (*frame).linesize[1] > 0
                        {
                            let ys = (*frame).linesize[0] as usize;
                            let uvs = (*frame).linesize[1] as usize;
                            let yp = std::slice::from_raw_parts((*frame).data[0], ys * h as usize);
                            let uvp = std::slice::from_raw_parts((*frame).data[1], uvs * ch);
                            Some(unpack_p010le_hdr(yp, ys, uvp, uvs, (w, h), spec))
                        } else if ff.pix_fmt_nv12 >= 0
                            && src_fmt == ff.pix_fmt_nv12
                            && !(*frame).data[0].is_null()
                            && !(*frame).data[1].is_null()
                            && (*frame).linesize[0] > 0
                            && (*frame).linesize[1] > 0
                        {
                            let ys = (*frame).linesize[0] as usize;
                            let uvs = (*frame).linesize[1] as usize;
                            let yp = std::slice::from_raw_parts((*frame).data[0], ys * h as usize);
                            let uvp = std::slice::from_raw_parts((*frame).data[1], uvs * ch);
                            Some(unpack_nv12_hdr(yp, ys, uvp, uvs, (w, h), spec))
                        } else {
                            None
                        };
                        if let Some(Ok(mut bgra)) = mapped {
                            if (dst_w, dst_h) != (w, h) {
                                bgra = scale_bgra_bilinear(&bgra, (w, h), (dst_w, dst_h));
                            }
                            return Ok(Some(VideoFrame {
                                time: self.last,
                                width: dst_w,
                                height: dst_h,
                                bgra,
                                surface: None,
                            }));
                        }
                    }

                    // reuse shared cpu nv12 unpacker for square-pixel 8-bit nv12 frames
                    if ff.pix_fmt_nv12 >= 0
                        && src_fmt == ff.pix_fmt_nv12
                        && (dst_w, dst_h) == (src_w as u32, src_h as u32)
                        && (src_w & 1 == 0)
                        && (src_h & 1 == 0)
                        && !(*frame).data[0].is_null()
                        && !(*frame).data[1].is_null()
                        && (*frame).linesize[0] > 0
                        && (*frame).linesize[0] == (*frame).linesize[1]
                    {
                        let pitch = (*frame).linesize[0] as usize;
                        let y_plane =
                            std::slice::from_raw_parts((*frame).data[0], pitch * src_h as usize);
                        let uv_plane = std::slice::from_raw_parts(
                            (*frame).data[1],
                            pitch * (src_h as usize / 2),
                        );
                        let (kr, kb) = match (*frame).colorspace {
                            AV_COL_SPC_BT470BG | AV_COL_SPC_SMPTE170M => (0.299, 0.114),
                            AV_COL_SPC_BT709 => (0.2126, 0.0722),
                            AV_COL_SPC_BT2020_NCL | AV_COL_SPC_BT2020_CL => (0.2627, 0.0593),
                            _ if dst_h >= 720 => (0.2126, 0.0722),
                            _ => (0.299, 0.114),
                        };
                        let studio = (*frame).color_range != AV_COL_RANGE_JPEG;
                        let picture = Area {
                            left: 0,
                            top: 0,
                            width: dst_w,
                            height: dst_h,
                        };
                        let rows = ycbcr_rows(kr, kb, studio, picture, (dst_w, dst_h));
                        if let Ok(bgra) = unpack_nv12(
                            y_plane,
                            uv_plane,
                            pitch,
                            (dst_w, dst_h),
                            picture,
                            CpuUnpack::from_rows(rows),
                        ) {
                            return Ok(Some(VideoFrame {
                                time: self.last,
                                width: dst_w,
                                height: dst_h,
                                bgra,
                                surface: None,
                            }));
                        }
                    }

                    let sws_cs = match (*frame).colorspace {
                        AV_COL_SPC_BT709 => SWS_CS_ITU709,
                        AV_COL_SPC_FCC => SWS_CS_FCC,
                        AV_COL_SPC_BT470BG | AV_COL_SPC_SMPTE170M => SWS_CS_ITU601,
                        AV_COL_SPC_SMPTE240M => SWS_CS_SMPTE240M,
                        AV_COL_SPC_BT2020_NCL | AV_COL_SPC_BT2020_CL => SWS_CS_BT2020,
                        _ if dst_h >= 720 => SWS_CS_ITU709,
                        _ => SWS_CS_ITU601,
                    };
                    let src_range = c_int::from((*frame).color_range == AV_COL_RANGE_JPEG);
                    let key = (src_w, src_h, src_fmt, dst_w, dst_h, sws_cs, src_range);
                    if self.sws.is_null() || self.sws_key != Some(key) {
                        if !self.sws.is_null() {
                            (ff.sws_free_context)(self.sws);
                            self.sws = std::ptr::null_mut();
                        }
                        self.sws = (ff.sws_get_context)(
                            src_w,
                            src_h,
                            src_fmt,
                            dst_w as c_int,
                            dst_h as c_int,
                            ff.pix_fmt_bgra,
                            SWS_BILINEAR,
                            std::ptr::null_mut(),
                            std::ptr::null_mut(),
                            std::ptr::null(),
                        );
                        if self.sws.is_null() {
                            return Err("libswscale could not create scaler context".to_string());
                        }
                        // configure yuv colorimetry and range explicitly for 10-bit and bt.709/2020
                        let inv_table = (ff.sws_get_coefficients)(sws_cs);
                        let dst_table = (ff.sws_get_coefficients)(SWS_CS_ITU709);
                        if !inv_table.is_null() && !dst_table.is_null() {
                            let _ = (ff.sws_set_colorspace_details)(
                                self.sws,
                                inv_table,
                                src_range,
                                dst_table,
                                1,
                                0,
                                1 << 16,
                                1 << 16,
                            );
                        }
                        self.sws_key = Some(key);
                    }

                    let row_bytes = dst_w as usize * 4;
                    let byte_len = row_bytes
                        .checked_mul(dst_h as usize)
                        .ok_or_else(|| "ffmpeg bgra buffer size overflowed".to_string())?;
                    let mut bgra = vec![0u8; byte_len];
                    let src_ptrs: [*const u8; 8] = (*frame).data.map(|p| p.cast_const());
                    let dst_ptrs: [*mut u8; 4] = [
                        bgra.as_mut_ptr(),
                        std::ptr::null_mut(),
                        std::ptr::null_mut(),
                        std::ptr::null_mut(),
                    ];
                    let dst_linesizes: [c_int; 4] = [row_bytes as c_int, 0, 0, 0];
                    let scaled = (ff.sws_scale)(
                        self.sws,
                        src_ptrs.as_ptr(),
                        (*frame).linesize.as_ptr(),
                        0,
                        src_h,
                        dst_ptrs.as_ptr(),
                        dst_linesizes.as_ptr(),
                    );
                    if scaled <= 0 {
                        return Err("libswscale failed to convert frame".to_string());
                    }
                    // keep alpha intact for yuva420p and force opaque alpha on opaque 10-bit/yuv paths
                    if src_fmt == ff.pix_fmt_yuv420p10le || src_fmt == ff.pix_fmt_p010le {
                        for pixel in bgra.as_chunks_mut::<4>().0 {
                            pixel[3] = 255;
                        }
                    }
                    let _ = ff.pix_fmt_yuva420p;
                    Ok(Some(VideoFrame {
                        time: self.last,
                        width: dst_w,
                        height: dst_h,
                        bgra,
                        surface: None,
                    }))
                }
            }
        }

        impl Drop for Video {
            fn drop(&mut self) {
                if !self.sw_frame.is_null() {
                    // safety: self.sw_frame was allocated by av_frame_alloc and freed once
                    unsafe { (self.demux.ff.av_frame_free)(&mut self.sw_frame) };
                }
                if !self.sws.is_null() {
                    // safety: self.sws was allocated by sws_getContext and freed once
                    unsafe { (self.demux.ff.sws_free_context)(self.sws) };
                    self.sws = std::ptr::null_mut();
                }
            }
        }

        impl VideoReader for Video {
            fn info(&self) -> MediaInfo {
                self.info
            }

            fn seek(&mut self, seconds: f64) -> Result<(), String> {
                let target = if seconds.is_finite() {
                    seconds.max(0.0)
                } else {
                    0.0
                };
                // keep the buffered frame for short forward seeks without flushing the codec
                if let Some(pending) = &self.pending
                    && pending.time <= target + NEAR
                    && target - pending.time <= FORWARD_STEP
                {
                    return Ok(());
                }
                self.pending = None;
                self.last = target;
                self.demux.seek(target)
            }

            fn read(&mut self) -> Result<Option<VideoFrame>, String> {
                if let Some(frame) = self.pending.take() {
                    return Ok(Some(frame));
                }
                self.decode_next()
            }
        }

        pub(in crate::video) struct Audio {
            demux: Demuxer,
            info: AudioInfo,
            swr: *mut c_void,
            swr_key: Option<(c_int, c_int, c_int)>,
            pending: Option<AudioChunk>,
            next: f64,
        }

        // safety: Audio owns its SwrContext and Demuxer exclusively on one sound thread
        unsafe impl Send for Audio {}

        impl Audio {
            pub(in crate::video) fn open(source: &MediaSource) -> Result<Option<Self>, String> {
                let Some(demux) = Demuxer::open(source, AVMEDIA_TYPE_AUDIO, false)? else {
                    return Ok(None);
                };
                let mut reader = Self {
                    info: AudioInfo {
                        rate: 0,
                        channels: 0,
                        duration: demux.duration,
                    },
                    demux,
                    swr: std::ptr::null_mut(),
                    swr_key: None,
                    pending: None,
                    next: 0.0,
                };
                // probe first audio chunk so sample rate and channel count are exact
                let first = reader
                    .decode_next(true)?
                    .ok_or_else(|| "the media has no audio samples".to_string())?;
                reader.pending = Some(first);
                Ok(Some(reader))
            }

            fn reset_resampler(&mut self) {
                if !self.swr.is_null() {
                    // safety: self.swr was allocated by swr_alloc_set_opts2 and freed once
                    unsafe { (self.demux.ff.swr_free)(&mut self.swr) };
                }
                self.swr_key = None;
            }

            fn decode_next(&mut self, probe: bool) -> Result<Option<AudioChunk>, String> {
                let ff = self.demux.ff;
                let mut empty_frames = 0usize;
                loop {
                    if !self.demux.next_raw_frame()? {
                        return Ok(None);
                    }
                    let frame = self.demux.frame;
                    // safety: demux.frame holds a decoded audio frame until next unref
                    unsafe {
                        let nb_samples = (*frame).nb_samples;
                        if nb_samples <= 0 {
                            empty_frames += 1;
                            if empty_frames > MAX_DISCARDED_FRAMES_PER_CALL {
                                return Err("ffmpeg exceeded empty audio frame limit".to_string());
                            }
                            continue;
                        }
                        let rate = (*frame).sample_rate;
                        let channels = (*frame).ch_layout.nb_channels;
                        if rate <= 0 || channels <= 0 || channels > MAX_AUDIO_CHANNELS {
                            return Err("ffmpeg decoded audio with invalid format".to_string());
                        }
                        if (nb_samples as usize)
                            .checked_mul(channels as usize)
                            .is_none_or(|total| total > MAX_AUDIO_FRAME_SAMPLES)
                        {
                            return Err("ffmpeg audio frame size exceeds host bounds".to_string());
                        }
                        let channels_u16 = u16::try_from(channels)
                            .map_err(|_| format!("the media's sound has {channels} channels"))?;
                        if probe {
                            self.info.rate = rate as u32;
                            self.info.channels = channels_u16;
                        } else if (rate as u32, channels_u16)
                            != (self.info.rate, self.info.channels)
                        {
                            return Err(
                                "the media's sound changed its rate or channels".to_string()
                            );
                        }

                        let fmt = (*frame).format;
                        let time = self.demux.frame_time().unwrap_or(self.next);
                        let samples = if fmt == ff.sample_fmt_flt {
                            if (*frame).data[0].is_null() {
                                return Err("ffmpeg gave an empty audio buffer".to_string());
                            }
                            let count = nb_samples as usize * channels as usize;
                            let bytes = std::slice::from_raw_parts((*frame).data[0], count * 4);
                            bytes
                                .as_chunks::<4>()
                                .0
                                .iter()
                                .map(|&word| f32::from_le_bytes(word))
                                .collect::<Vec<f32>>()
                        } else {
                            let key = (fmt, rate, channels);
                            if self.swr.is_null() || self.swr_key != Some(key) {
                                self.reset_resampler();
                                let mut layout = (*frame).ch_layout;
                                let mut owned_default = false;
                                if layout.order == 0 {
                                    layout = AvChannelLayout::default();
                                    (ff.av_channel_layout_default)(&mut layout, channels);
                                    owned_default = true;
                                }
                                let set = (ff.swr_alloc_set_opts2)(
                                    &mut self.swr,
                                    &layout,
                                    ff.sample_fmt_flt,
                                    rate,
                                    &layout,
                                    fmt,
                                    rate,
                                    0,
                                    std::ptr::null_mut(),
                                );
                                if owned_default {
                                    (ff.av_channel_layout_uninit)(&mut layout);
                                }
                                if set < 0 || self.swr.is_null() {
                                    self.reset_resampler();
                                    return Err(format!(
                                        "libswresample could not configure resampler ({set})"
                                    ));
                                }
                                let init = (ff.swr_init)(self.swr);
                                if init < 0 {
                                    self.reset_resampler();
                                    return Err(format!(
                                        "libswresample could not initialize ({init})"
                                    ));
                                }
                                self.swr_key = Some(key);
                            }

                            let max_out = (ff.swr_get_out_samples)(self.swr, nb_samples);
                            if max_out < 0 {
                                return Err(format!(
                                    "libswresample sample estimate failed ({max_out})"
                                ));
                            }
                            let capacity = (max_out as usize).max(nb_samples as usize);
                            let total_floats = capacity
                                .checked_mul(channels as usize)
                                .filter(|&total| total <= MAX_AUDIO_FRAME_SAMPLES)
                                .ok_or_else(|| {
                                    "libswresample output buffer exceeds host bounds".to_string()
                                })?;
                            let mut out = vec![0.0f32; total_floats];
                            let mut out_ptr = out.as_mut_ptr().cast::<u8>();
                            let converted = (ff.swr_convert)(
                                self.swr,
                                &mut out_ptr,
                                capacity as c_int,
                                (*frame).extended_data.cast(),
                                nb_samples,
                            );
                            if converted < 0 {
                                return Err(format!("libswresample convert failed ({converted})"));
                            }
                            out.truncate(converted as usize * channels as usize);
                            out
                        };
                        self.next = time
                            + (samples.len() / usize::from(self.info.channels)) as f64
                                / f64::from(self.info.rate);
                        return Ok(Some(AudioChunk { time, samples }));
                    }
                }
            }
        }

        impl Drop for Audio {
            fn drop(&mut self) {
                self.reset_resampler();
            }
        }

        impl AudioReader for Audio {
            fn info(&self) -> AudioInfo {
                self.info
            }

            fn seek(&mut self, seconds: f64) -> Result<(), String> {
                // include 80ms preroll so predictive codecs like opus converge before target
                const AUDIO_PREROLL: f64 = 0.08;
                let seconds = if seconds.is_finite() {
                    seconds.max(0.0)
                } else {
                    0.0
                };
                let target = (seconds - AUDIO_PREROLL).max(0.0);
                self.pending = None;
                self.reset_resampler();
                self.next = target;
                self.demux.seek(target)
            }

            fn read(&mut self) -> Result<Option<AudioChunk>, String> {
                if let Some(chunk) = self.pending.take() {
                    return Ok(Some(chunk));
                }
                self.decode_next(false)
            }
        }
    }

    enum ReaderKind {
        #[cfg(target_pointer_width = "64")]
        Ffmpeg(ffmpeg::Video),
        Gstreamer(GstReader),
    }

    pub(super) struct Reader(ReaderKind);

    impl Reader {
        pub(super) fn open(source: &MediaSource) -> Result<Self, String> {
            #[cfg(target_pointer_width = "64")]
            {
                if ffmpeg::available() {
                    match ffmpeg::Video::open(source) {
                        Ok(video) => return Ok(Self(ReaderKind::Ffmpeg(video))),
                        Err(ff_err) => {
                            return GstReader::open(source)
                                .map(|gst| Self(ReaderKind::Gstreamer(gst)))
                                .map_err(|_| ff_err);
                        }
                    }
                }
            }
            GstReader::open(source).map(|gst| Self(ReaderKind::Gstreamer(gst)))
        }
    }

    impl VideoReader for Reader {
        fn info(&self) -> MediaInfo {
            match &self.0 {
                #[cfg(target_pointer_width = "64")]
                ReaderKind::Ffmpeg(video) => video.info(),
                ReaderKind::Gstreamer(video) => video.info(),
            }
        }

        fn last_frame_duration(&self) -> Option<f64> {
            match &self.0 {
                #[cfg(target_pointer_width = "64")]
                ReaderKind::Ffmpeg(video) => video.last_frame_duration(),
                ReaderKind::Gstreamer(video) => video.last_frame_duration(),
            }
        }

        fn seek(&mut self, seconds: f64) -> Result<(), String> {
            match &mut self.0 {
                #[cfg(target_pointer_width = "64")]
                ReaderKind::Ffmpeg(video) => video.seek(seconds),
                ReaderKind::Gstreamer(video) => video.seek(seconds),
            }
        }

        fn read(&mut self) -> Result<Option<VideoFrame>, String> {
            match &mut self.0 {
                #[cfg(target_pointer_width = "64")]
                ReaderKind::Ffmpeg(video) => video.read(),
                ReaderKind::Gstreamer(video) => video.read(),
            }
        }
    }

    enum SoundKind {
        #[cfg(target_pointer_width = "64")]
        Ffmpeg(ffmpeg::Audio),
        Gstreamer(GstSound),
    }

    pub(super) struct Sound(SoundKind);

    impl Sound {
        pub(super) fn open(source: &MediaSource) -> Result<Self, String> {
            #[cfg(target_pointer_width = "64")]
            {
                if ffmpeg::available() {
                    match ffmpeg::Audio::open(source) {
                        Ok(Some(audio)) => return Ok(Self(SoundKind::Ffmpeg(audio))),
                        // a second decoder can help with an unknown codec, never an absent track
                        Ok(None) => return Err("the media has no audio stream".to_string()),
                        Err(ff_err) => {
                            return GstSound::open(source)
                                .map(|gst| Self(SoundKind::Gstreamer(gst)))
                                .map_err(|_| ff_err);
                        }
                    }
                }
            }
            GstSound::open(source).map(|gst| Self(SoundKind::Gstreamer(gst)))
        }
    }

    impl AudioReader for Sound {
        fn info(&self) -> AudioInfo {
            match &self.0 {
                #[cfg(target_pointer_width = "64")]
                SoundKind::Ffmpeg(audio) => audio.info(),
                SoundKind::Gstreamer(audio) => audio.info(),
            }
        }

        fn seek(&mut self, seconds: f64) -> Result<(), String> {
            match &mut self.0 {
                #[cfg(target_pointer_width = "64")]
                SoundKind::Ffmpeg(audio) => audio.seek(seconds),
                SoundKind::Gstreamer(audio) => audio.seek(seconds),
            }
        }

        fn read(&mut self) -> Result<Option<AudioChunk>, String> {
            match &mut self.0 {
                #[cfg(target_pointer_width = "64")]
                SoundKind::Ffmpeg(audio) => audio.read(),
                SoundKind::Gstreamer(audio) => audio.read(),
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::DesktopVideo;
    use ceri_engine::{MediaDecoder, MediaSource};
    use std::path::PathBuf;

    // ten 64x32 frames at ten a second, key frames at 0 and 0.5 s, frame n grey at luma
    // 16 + 10n, so its rgb level is about 11.6n
    fn reel() -> PathBuf {
        fixture("reel")
    }

    fn fixture(stem: &str) -> PathBuf {
        let extension = if cfg!(any(target_os = "windows", target_os = "macos")) {
            "mp4"
        } else {
            "webm"
        };
        [
            env!("CARGO_MANIFEST_DIR"),
            "tests",
            "fixtures",
            &format!("{stem}.{extension}"),
        ]
        .iter()
        .collect()
    }

    // the reel's pictures over a mono 48 kHz sound: half a second of silence, then a 440 Hz
    // tone at half scale, aac in the mp4 and opus in the webm
    fn voiced() -> PathBuf {
        fixture("voiced")
    }

    // each sample with its media time
    fn timed(reader: &mut dyn ceri_engine::AudioReader) -> Vec<(f64, f32)> {
        let rate = f64::from(reader.info().rate);
        let mut timed = Vec::new();
        while let Some(chunk) = reader.read().expect("sound should decode") {
            timed.extend(
                chunk
                    .samples
                    .iter()
                    .enumerate()
                    .map(|(index, &sample)| (chunk.time + index as f64 / rate, sample)),
            );
        }
        timed
    }

    fn loudness(timed: &[(f64, f32)], from: f64, to: f64) -> f32 {
        let window: Vec<f32> = timed
            .iter()
            .filter(|(time, _)| (from..to).contains(time))
            .map(|&(_, sample)| sample)
            .collect();
        assert!(!window.is_empty(), "no sound between {from} and {to}");
        (window.iter().map(|sample| sample * sample).sum::<f32>() / window.len() as f32).sqrt()
    }

    #[test]
    fn a_file_decodes_to_timed_sound_from_where_it_seeks() {
        let mut sound = DesktopVideo
            .open_audio(&MediaSource::File(voiced()))
            .expect("the fixture's sound should open");
        let info = sound.info();
        assert_eq!((info.rate, info.channels), (48_000, 1));
        assert!((info.duration - 1.0).abs() < 0.05, "{}", info.duration);
        let whole = timed(&mut *sound);
        // half scale passes a quarter of it 0.19 ms into the tone
        let onset = whole
            .iter()
            .find(|(_, sample)| sample.abs() > 0.25)
            .map_or(f64::NAN, |&(time, _)| time);
        assert!((onset - 0.5002).abs() < 0.002, "{onset}");
        assert!(loudness(&whole, 0.0, 0.45) < 0.02);
        let tone = loudness(&whole, 0.55, 0.95);
        assert!((tone - 0.354).abs() < 0.06, "{tone}");
        let end = whole.last().map_or(f64::NAN, |&(time, _)| time);
        assert!((end - 1.0).abs() < 0.03, "{end}");

        sound.seek(0.7).expect("the seek should land");
        let after = timed(&mut *sound);
        let start = after.first().map_or(f64::NAN, |&(time, _)| time);
        assert!((0.5..=0.7).contains(&start), "{start}");
        let sought_tone = loudness(&after, 0.7, 0.9);
        assert!(
            (sought_tone - 0.354).abs() < 0.06,
            "start={start} len={} tone={sought_tone}",
            after.len()
        );
    }

    #[test]
    fn ogg_opus_trims_both_ends_and_seeks_to_the_tone() {
        let mime = "audio/ogg; codecs=\"opus\"";
        if !DesktopVideo.codec_capabilities().opus {
            assert_eq!(DesktopVideo.can_play(mime), "");
            return;
        }
        let bytes = include_bytes!("../tests/fixtures/voiced.ogg");
        let file = fixture("voiced").with_extension("ogg");
        for source in [
            MediaSource::File(file),
            MediaSource::Bytes {
                body: ceri_engine::MediaBytes::Static(bytes),
                mime_type: "audio/ogg".into(),
            },
        ] {
            let mut reader = DesktopVideo.open_audio(&source).expect("open Ogg Opus");
            let info = reader.info();
            assert_eq!((info.rate, info.channels), (48_000, 1));
            let whole = timed(&mut *reader);
            let onset = whole.iter().find(|(_, s)| s.abs() > 0.25).unwrap().0;
            assert!((onset - 0.5002).abs() < 0.002, "onset {onset}");
            assert!(loudness(&whole, 0.0, 0.45) < 0.02);
            assert!((loudness(&whole, 0.55, 0.95) - 0.354).abs() < 0.06);
            assert!((info.duration - 1.0).abs() < 0.01, "{info:?}");
            if cfg!(target_os = "windows") {
                assert_eq!(whole.len(), 48_024);
                assert_eq!(info.duration, 1.0005);
            }
            reader.seek(0.7).unwrap();
            let after = timed(&mut *reader);
            assert!((loudness(&after, 0.7, 0.9) - 0.354).abs() < 0.06);
            reader.seek(0.15).unwrap();
            let before = timed(&mut *reader);
            assert!(loudness(&before, 0.15, 0.45) < 0.02);
        }
        assert_eq!(DesktopVideo.can_play(mime), "probably");
    }

    #[test]
    fn ogg_vorbis_decodes_from_its_start_and_from_where_it_seeks() {
        let has_vorbis = DesktopVideo.codec_capabilities().vorbis;
        let answer = DesktopVideo.can_play("audio/ogg; codecs=vorbis");
        assert_eq!(answer, if has_vorbis { "probably" } else { "" });
        if !has_vorbis {
            return;
        }
        let source = MediaSource::Bytes {
            body: ceri_engine::MediaBytes::Static(include_bytes!("../tests/fixtures/vorbis.ogg")),
            mime_type: "audio/ogg".into(),
        };
        let mut reader = DesktopVideo.open_audio(&source).expect("open Ogg Vorbis");
        let info = reader.info();
        assert_eq!((info.rate, info.channels), (44_100, 1));
        assert!((info.duration - 1.0).abs() < 0.01, "{info:?}");
        let whole = timed(&mut *reader);
        assert!(loudness(&whole, 0.0, 0.45) < 0.02);
        assert!((loudness(&whole, 0.55, 0.95) - 0.354).abs() < 0.06);
        reader.seek(0.7).unwrap();
        assert!((loudness(&timed(&mut *reader), 0.7, 0.9) - 0.354).abs() < 0.06);
        reader.seek(0.15).unwrap();
        assert!(loudness(&timed(&mut *reader), 0.15, 0.45) < 0.02);
    }

    #[test]
    fn web_audio_decodes_ogg_opus_at_the_context_rate() {
        if !DesktopVideo.codec_capabilities().opus {
            return;
        }
        let bytes = include_bytes!("../tests/fixtures/voiced.ogg");
        let page = format!(
            r#"<script>
            const context = new AudioContext({{ sampleRate: 24000 }});
            const data = new Uint8Array({bytes:?});
            context.decodeAudioData(data.buffer).then(audio => {{
                const channel = audio.getChannelData(0);
                const peak = start => {{
                    let value = 0;
                    for (let i = start; i < start + 1200; i++) value = Math.max(value, Math.abs(channel[i]));
                    return value;
                }};
                console.log([data.byteLength, audio.sampleRate, audio.numberOfChannels,
                    Math.abs(audio.duration - 1) < 0.01, peak(2400) < 0.02, peak(15600) > 0.4].join());
                context.close();
            }}, e => console.log(e.name));
        </script>"#
        );
        let mut resources = ceri_engine::ResourceBundle::default();
        resources
            .insert("/index.html", "text/html", page.into_bytes())
            .unwrap();
        let mut browser = crate::with_desktop_media(ceri_engine::Browser::new(resources));
        browser.navigate("https://app.ceri.invalid/").unwrap();
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(60);
        while browser.console_logs().is_empty() && std::time::Instant::now() < deadline {
            browser.pump().unwrap();
            std::thread::sleep(std::time::Duration::from_millis(5));
        }
        assert_eq!(browser.console_logs(), ["0,24000,1,true,true,true"]);
    }

    #[test]
    fn pictures_decode_past_a_sound_and_no_sound_fails_fast() {
        let mut reader = DesktopVideo
            .open(&MediaSource::File(voiced()))
            .expect("the fixture's pictures should open");
        let mut frames = 0;
        while reader.read().expect("frames should decode").is_some() {
            frames += 1;
        }
        assert_eq!(frames, 10);
        let started = std::time::Instant::now();
        assert!(DesktopVideo.open_audio(&MediaSource::File(reel())).is_err());
        assert!(started.elapsed().as_secs_f64() < 2.0);
    }

    // a gpu decoder's frame is read back from its surface
    fn rows(frame: ceri_engine::VideoFrame) -> Vec<u8> {
        match frame.surface {
            Some(surface) => surface.read().expect("a surface should read back"),
            None => frame.bgra,
        }
    }

    // the files and app origins hand over canonical paths, verbatim on windows
    #[test]
    fn canonical_paths_open() {
        let canonical = |path: PathBuf| MediaSource::File(path.canonicalize().expect("a fixture"));
        assert!(DesktopVideo.open(&canonical(reel())).is_ok());
        assert!(DesktopVideo.open_audio(&canonical(voiced())).is_ok());
    }

    #[test]
    fn a_file_decodes_to_timed_frames_of_its_natural_size() {
        let mut reader = DesktopVideo
            .open(&MediaSource::File(reel()))
            .expect("the fixture should open");
        let info = reader.info();
        assert_eq!((info.width, info.height), (64, 32));
        assert!((info.duration - 1.0).abs() < 0.05, "{}", info.duration);
        let mut frames = Vec::new();
        while let Some(frame) = reader.read().expect("frames should decode") {
            let (time, size) = (frame.time, (frame.width, frame.height));
            let bgra = rows(frame);
            assert_eq!((size, bgra.len()), ((64, 32), 64 * 32 * 4));
            frames.push((time, bgra[(16 * 64 + 32) * 4 + 2]));
        }
        assert_eq!(frames.len(), 10, "{frames:?}");
        for (index, (time, level)) in frames.iter().enumerate() {
            assert!((time - index as f64 / 10.0).abs() < 0.01, "{frames:?}");
            let expected = index as f64 * 11.6;
            assert!((f64::from(*level) - expected).abs() < 8.0, "{frames:?}");
        }
    }

    #[cfg(any(target_os = "windows", target_os = "macos"))]
    #[test]
    fn webm_preserves_the_unpadded_audio_samples_with_or_without_duration() {
        let vorbis = include_bytes!("../tests/fixtures/vp8-vorbis.webm").to_vec();
        let mut untimed = vorbis.clone();
        // replace duration with a void of the same size
        untimed[235..238].copy_from_slice(&[0xec, 0x40, 8]);
        let opus = include_bytes!("../tests/fixtures/stream-audio.webm").to_vec();
        let has_vorbis = DesktopVideo.codec_capabilities().vorbis;
        for bytes in [opus, vorbis, untimed]
            .into_iter()
            .take(if has_vorbis { 3 } else { 1 })
        {
            let source = MediaSource::Bytes {
                body: bytes.into(),
                mime_type: "video/webm".into(),
            };
            let mut reader = DesktopVideo.open_audio(&source).unwrap();
            let mut frames = 0;
            while let Some(chunk) = reader.read().unwrap() {
                assert!((chunk.time - frames as f64 / 48_000.0).abs() < 0.00001);
                frames += chunk.samples.len();
            }
            assert_eq!(frames, 48_000);
        }
    }

    // apple's vp9 decoder takes no picture under 64 pixels on a side, so macos reads the same
    // clips at twice the size
    #[cfg(target_os = "macos")]
    const STREAM_VIDEO: &[u8] = include_bytes!("../tests/fixtures/stream-video-128.webm");
    #[cfg(target_os = "macos")]
    const STREAM_AV: &[u8] = include_bytes!("../tests/fixtures/stream-av-128.webm");
    #[cfg(not(target_os = "macos"))]
    const STREAM_VIDEO: &[u8] = include_bytes!("../tests/fixtures/stream-video.webm");
    #[cfg(not(target_os = "macos"))]
    const STREAM_AV: &[u8] = include_bytes!("../tests/fixtures/stream-av.webm");

    #[test]
    fn webm_without_duration_ends_at_the_decoded_track_boundary() {
        let mut resources = ceri_engine::ResourceBundle::default();
        for (path, mime, bytes) in [
            ("/picture", "video/webm", STREAM_VIDEO),
            (
                "/sound",
                "audio/webm",
                &include_bytes!("../tests/fixtures/stream-audio.webm")[..],
            ),
            ("/both", "video/webm", STREAM_AV),
        ] {
            resources.insert(path, mime, bytes.to_vec()).unwrap();
        }
        resources
            .insert(
                "/index.html",
                "text/html",
                br#"
            <video muted id="picture" src="/picture"></video>
            <audio muted id="sound" src="/sound"></audio>
            <video muted id="both" src="/both"></video>
            <script>
            for (const id of ['picture', 'sound', 'both']) {
                const v = document.getElementById(id);
                let last, plays = 0;
                v.ondurationchange = () => { last = v.duration; };
                v.onloadedmetadata = () => { if (isNaN(v.duration)) console.log('missing:' + id); };
                v.onerror = () => console.log('error:' + id);
                v.onended = () => {
                    const expected = id === 'both' ? 0.3135 : 1;
                    if (Math.abs(v.duration - expected) < 0.002 && v.currentTime === v.duration &&
                        last === v.duration && v.paused) {
                        console.log('ok:' + id);
                        if (++plays === 1) v.play();
                    } else console.log('wrong:' + [id, v.duration, v.currentTime, last]);
                };
                v.play();
            }
            </script>"#
                    .to_vec(),
            )
            .unwrap();
        let mut browser = crate::with_desktop_media(ceri_engine::Browser::new(resources));
        browser.navigate("https://app.ceri.invalid/").unwrap();
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(60);
        loop {
            browser.pump().unwrap();
            browser.advance_time(47).unwrap();
            let logs = browser.console_logs();
            assert!(
                std::time::Instant::now() < deadline && logs.iter().all(|l| l.starts_with("ok:")),
                "{logs:?}"
            );
            if logs.len() == 6 {
                break;
            }
            std::thread::sleep(std::time::Duration::from_millis(3));
        }
    }

    #[test]
    fn desktop_media_capabilities_agree_with_what_the_elements_play() {
        let mut resources = ceri_engine::ResourceBundle::default();
        resources
            .insert(
                "/index.html",
                "text/html",
                br#"
            <script>
                (async () => {
                    const element = document.createElement('video');
                    for (const [kind, contentType] of [
                        ['video', 'video/mp4; codecs="avc1.42E01E"'],
                        ['video', 'video/webm; codecs="vp8"'],
                        ['video', 'video/mp4; codecs="mp4v.20.9"'],
                        ['audio', 'audio/mp4; codecs="mp4a.40.2"'],
                        ['audio', 'audio/webm; codecs="opus"'],
                        ['audio', 'audio/mpeg'],
                    ]) {
                        const track = { contentType, width: 64, height: 32, bitrate: 1e5, framerate: 30 };
                        const ask = async (type) => (await navigator.mediaCapabilities
                            .decodingInfo({ type, [kind]: track })).supported;
                        const file = element.canPlayType(contentType) !== '';
                        const streamed = MediaSource.isTypeSupported(contentType);
                        console.log([contentType, await ask('file') === file,
                            await ask('media-source') === streamed].join());
                    }
                })();
            </script>"#
                    .to_vec(),
            )
            .unwrap();
        let mut browser = crate::with_desktop_media(ceri_engine::Browser::new(resources));
        browser.navigate("https://app.ceri.invalid/").unwrap();
        let logs = browser.console_logs();
        assert_eq!(logs.len(), 6, "{logs:?}");
        assert!(
            logs.iter().all(|line| line.ends_with(",true,true")),
            "{logs:?}"
        );
    }

    #[test]
    fn desktop_media_presents_the_sought_frame_to_the_page() {
        let mut resources = ceri_engine::ResourceBundle::default();
        let mime = if cfg!(target_os = "windows") {
            "video/mp4"
        } else {
            "video/webm"
        };
        resources
            .insert("/reel", mime, std::fs::read(reel()).unwrap())
            .unwrap();
        resources
            .insert(
                "/index.html",
                "text/html",
                br#"
            <video id="v" muted src="/reel"></video>
            <script>
                const v = document.getElementById('v');
                v.addEventListener('loadeddata', () => { v.currentTime = 0.65; });
                v.addEventListener('seeked', () => {
                    const ctx = document.createElement('canvas').getContext('2d');
                    ctx.drawImage(v, 0, 0);
                    const pixel = ctx.getImageData(32, 16, 1, 1).data;
                    console.log('frame:' + pixel[0] + ',' + pixel[3]);
                });
            </script>"#
                    .to_vec(),
            )
            .unwrap();
        let mut browser = crate::with_desktop_media(ceri_engine::Browser::new(resources));
        browser.navigate("https://app.ceri.invalid/").unwrap();
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(60);
        loop {
            browser.pump().unwrap();
            browser.advance_time(16).unwrap();
            if let Some(pixel) = browser
                .console_logs()
                .iter()
                .find_map(|s| s.strip_prefix("frame:"))
            {
                let (level, alpha) = pixel.split_once(',').unwrap();
                assert_eq!(alpha, "255");
                assert!((62..=78).contains(&level.parse::<u8>().unwrap()), "{pixel}");
                break;
            }
            assert!(
                std::time::Instant::now() < deadline,
                "no frame after seek: {:?}",
                browser.console_logs()
            );
            std::thread::sleep(std::time::Duration::from_millis(5));
        }
    }

    #[test]
    fn avcc_lengths_with_a_start_code_prefix_still_delimit_nals() {
        let config = super::annexb::AvccConfig {
            nal_len_size: 4,
            param_sets: vec![0, 0, 0, 1, 0x67],
        };
        let mut sample = vec![0, 0, 1, 12, 0x65];
        sample.resize(4 + 268, 0x44);
        sample.extend_from_slice(&[0, 0, 0, 2, 6, 8]);
        let decoded = super::annexb::to_annexb(&sample, Some(&config), true).unwrap();
        assert_eq!(&decoded[..10], &[0, 0, 0, 1, 0x67, 0, 0, 0, 1, 0x65]);
        assert_eq!(&decoded[277..], &[0, 0, 0, 1, 6, 8]);
        assert_eq!(
            super::annexb::to_annexb(&decoded, None, true).unwrap(),
            decoded
        );
    }

    #[test]
    fn desktop_media_source_streams_then_seeks_across_fragments() {
        if host_lacks_codecs() {
            assert!(!DesktopVideo.codec_capabilities().h264);
            return;
        }
        let mut resources = ceri_engine::ResourceBundle::default();
        let page = r#"
            <video id="v" muted></video>
            <script>
                const v = document.getElementById('v');
                const bytes = new Uint8Array(FRAGMENTS);
                const source = new MediaSource();
                const url = URL.createObjectURL(source);
                const ctx = document.createElement('canvas').getContext('2d');
                function red() {
                    ctx.drawImage(v, 0, 0);
                    return ctx.getImageData(12, 41, 1, 1).data[0];
                }
                source.addEventListener('sourceopen', () => {
                    URL.revokeObjectURL(url);
                    const sb = source.addSourceBuffer('video/mp4; codecs="avc1.42E01E"');
                    let part = 0;
                    sb.onerror = () => console.log('append error');
                    sb.onupdateend = () => {
                        if (++part === 1) sb.appendBuffer(bytes.subarray(742, 1000));
                        else if (part === 2) sb.appendBuffer(bytes.subarray(1000, 1857));
                        else if (part === 4) {
                            source.endOfStream();
                            v.currentTime = 0.91;
                        }
                    };
                    v.onloadeddata = () => {
                        console.log('first:' + [source.readyState, sb.buffered.end(0), red()]);
                        v.play();
                    };
                    v.onwaiting = () => {
                        if (v.currentTime < 0.39) return;
                        console.log('waiting:' + [v.currentTime, v.ended, v.paused]);
                        v.pause();
                        sb.appendBuffer(bytes.subarray(1857));
                    };
                    v.onseeked = () => {
                        console.log('last:' + [source.readyState, v.duration, v.buffered.end(0), red()]);
                        v.removeAttribute('src');
                        v.load();
                    };
                    sb.appendBuffer(bytes.subarray(0, 742));
                });
                source.onsourceclose = () => console.log('closed:' + source.sourceBuffers.length);
                v.onerror = () => console.log('video error');
                v.src = url;
            </script>"#
            .replace("FRAGMENTS", &format!("{:?}", include_bytes!("../tests/fixtures/fragmented.mp4")));
        resources
            .insert("/index.html", "text/html", page.into_bytes())
            .unwrap();
        let mut browser = crate::with_desktop_media(ceri_engine::Browser::new(resources));
        browser.navigate("https://app.ceri.invalid/").unwrap();
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(60);
        loop {
            browser.pump().unwrap();
            browser.advance_time(16).unwrap();
            let logs = browser.console_logs();
            if logs.iter().any(|s| s == "closed:0") {
                assert_eq!(logs.len(), 4, "{logs:?}");
                let first = logs[0].strip_prefix("first:open,0.4,").unwrap();
                assert!(first.parse::<u8>().unwrap() > 180, "{logs:?}");
                assert_eq!(logs[1], "waiting:0.4,false,false");
                let last = logs[2].strip_prefix("last:ended,1,1,").unwrap();
                assert!(last.parse::<u8>().unwrap() < 45, "{logs:?}");
                break;
            }
            assert!(
                std::time::Instant::now() < deadline,
                "stream stalled: {logs:?}"
            );
            std::thread::sleep(std::time::Duration::from_millis(5));
        }
    }

    #[test]
    fn desktop_media_source_switches_resolution_at_a_new_initialization_segment() {
        if host_lacks_codecs() {
            return;
        }
        let mut resources = ceri_engine::ResourceBundle::default();
        // 0.4 s of red at 64x48, then a second initialization segment and 0.4 s of blue at 96x54
        let page = r#"
            <video id="v" muted></video>
            <script>
                const v = document.getElementById('v');
                const bytes = new Uint8Array(FRAGMENTS);
                const source = new MediaSource();
                const ctx = document.createElement('canvas').getContext('2d');
                function shown() {
                    ctx.canvas.width = v.videoWidth;
                    ctx.canvas.height = v.videoHeight;
                    ctx.drawImage(v, 0, 0);
                    const p = ctx.getImageData(5, 5, 1, 1).data;
                    return [v.currentTime, v.videoWidth, v.videoHeight, p[2] > p[0] ? 'blue' : 'red'];
                }
                source.addEventListener('sourceopen', () => {
                    const sb = source.addSourceBuffer('video/mp4; codecs="avc1.42C00A"');
                    let part = 0;
                    sb.onerror = () => console.log('append error');
                    sb.onupdateend = () => {
                        if (++part === 1) {
                            sb.appendBuffer(bytes.subarray(1587));
                        } else {
                            console.log('buffered:' + [sb.buffered.length, sb.buffered.end(0)]);
                            source.endOfStream();
                        }
                    };
                    sb.appendBuffer(bytes.subarray(0, 1587));
                });
                v.onloadeddata = () => {
                    console.log('first:' + shown());
                    v.play();
                };
                v.onended = () => console.log('ended:' + shown());
                v.onerror = () => console.log('video error');
                v.src = URL.createObjectURL(source);
            </script>"#
            .replace("FRAGMENTS", &format!("{:?}", include_bytes!("../tests/fixtures/switch.mp4")));
        resources
            .insert("/index.html", "text/html", page.into_bytes())
            .unwrap();
        let mut browser = crate::with_desktop_media(ceri_engine::Browser::new(resources));
        browser.navigate("https://app.ceri.invalid/").unwrap();
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(60);
        loop {
            browser.pump().unwrap();
            browser.advance_time(16).unwrap();
            let logs = browser.console_logs();
            if logs
                .iter()
                .any(|s| s.starts_with("ended:") || s.contains("error"))
            {
                assert_eq!(
                    logs,
                    [
                        "buffered:1,0.8",
                        "first:0,64,48,red",
                        "ended:0.8,96,54,blue"
                    ]
                );
                break;
            }
            assert!(
                std::time::Instant::now() < deadline,
                "stream stalled: {logs:?}"
            );
            std::thread::sleep(std::time::Duration::from_millis(5));
        }
    }

    fn play_split_stream(script: &str) -> (Vec<String>, f32) {
        play_tracks(
            script,
            include_bytes!("../tests/fixtures/fragmented.mp4"),
            include_bytes!("../tests/fixtures/fragmented-audio.mp4"),
        )
    }

    fn play_tracks(script: &str, video: &[u8], audio: &[u8]) -> (Vec<String>, f32) {
        let page = r#"
            <video id="v"></video>
            <script>
                const v = document.getElementById('v');
                const video = new Uint8Array(VIDEO_BYTES);
                const audio = new Uint8Array(AUDIO_BYTES);
                const ms = new MediaSource();
                ms.onsourceopen = () => { START_STREAM };
                v.onerror = () => console.log('failed:' + v.error.code);
                v.src = URL.createObjectURL(ms);
            </script>"#
            .replace("START_STREAM", script)
            .replace("VIDEO_BYTES", &format!("{video:?}"))
            .replace("AUDIO_BYTES", &format!("{audio:?}"));
        let mut resources = ceri_engine::ResourceBundle::default();
        resources
            .insert("/index.html", "text/html", page.into_bytes())
            .unwrap();
        play_media_page(resources)
    }

    #[test]
    fn desktop_text_track_cues_enter_and_exit_as_a_video_plays() {
        if host_lacks_codecs() {
            return;
        }
        let mut resources = ceri_engine::ResourceBundle::default();
        let page = br#"<video id="v" muted src="/clip.mp4"><track id="t" kind="captions" src="/captions.vtt" default></video><script>
            const v = document.getElementById('v');
            const t = document.getElementById('t');
            t.onload = () => {
                for (const cue of t.track.cues) {
                    cue.onenter = () => console.log('enter ' + cue.id + ' ' + (v.currentTime >= cue.startTime));
                    cue.onexit = () => console.log('exit ' + cue.id + ' ' + (v.currentTime >= cue.endTime));
                }
                v.play();
            };
            t.addEventListener('cuechange', () => console.log('change ' + [...t.track.activeCues].map((c) => c.text)));
            v.onended = () => console.log('end:' + v.currentTime);
        </script>"#;
        let captions =
            "WEBVTT\n\na\n00:00.200 --> 00:00.500\nfirst\n\nb\n00:00.600 --> 00:00.800\nsecond\n";
        resources
            .insert("/index.html", "text/html", page.to_vec())
            .unwrap();
        resources
            .insert("/captions.vtt", "text/vtt", captions.as_bytes().to_vec())
            .unwrap();
        resources
            .insert(
                "/clip.mp4",
                "video/mp4",
                include_bytes!("../tests/fixtures/fragmented.mp4").to_vec(),
            )
            .unwrap();
        let (logs, _) = play_media_page(resources);
        assert_eq!(
            logs,
            [
                "enter a true",
                "change first",
                "exit a true",
                "change ",
                "enter b true",
                "change second",
                "exit b true",
                "change ",
                "end:1"
            ]
        );
    }

    #[test]
    fn desktop_text_track_cues_follow_seeks_while_paused() {
        if host_lacks_codecs() {
            return;
        }
        let mut resources = ceri_engine::ResourceBundle::default();
        let page = br#"<video id="v" muted src="/clip.mp4"><track id="t" kind="metadata" src="/cues.vtt" default></video><script>
            const v = document.getElementById('v');
            const t = document.getElementById('t');
            const stops = [0.3, 0.7, 0.9];
            t.addEventListener('cuechange', () => console.log('cuechange ' + [...t.track.activeCues].map((c) => c.id)));
            t.track.addEventListener('cuechange', () => console.log('track cuechange'));
            v.onseeked = () => {
                console.log('seeked ' + v.currentTime);
                const next = stops.shift();
                if (next !== undefined) {
                    v.currentTime = next;
                } else {
                    const html = t.track.cues[1].getCueAsHTML();
                    console.log('end:' + html.childNodes.length + ' ' + html.firstChild.nodeName + ' ' + html.firstChild.title + ' ' + html.textContent);
                }
            };
            t.onload = () => {
                for (const c of t.track.cues) {
                    c.onenter = () => console.log('enter ' + c.id);
                    c.onexit = () => console.log('exit ' + c.id);
                }
                if (v.readyState >= 2) v.currentTime = stops.shift();
                else v.onloadeddata = () => { v.currentTime = stops.shift(); };
            };
        </script>"#;
        let cues = "WEBVTT\n\na\n00:00.200 --> 00:00.500\nfirst\n\nb\n00:00.600 --> 00:00.800\n<v Bob>second</v>\n";
        resources
            .insert("/index.html", "text/html", page.to_vec())
            .unwrap();
        resources
            .insert("/cues.vtt", "text/vtt", cues.as_bytes().to_vec())
            .unwrap();
        resources
            .insert(
                "/clip.mp4",
                "video/mp4",
                include_bytes!("../tests/fixtures/fragmented.mp4").to_vec(),
            )
            .unwrap();
        let (logs, _) = play_media_page(resources);
        assert_eq!(
            logs,
            [
                "enter a",
                "track cuechange",
                "cuechange a",
                "seeked 0.3",
                "exit a",
                "enter b",
                "track cuechange",
                "cuechange b",
                "seeked 0.7",
                "exit b",
                "track cuechange",
                "cuechange ",
                "seeked 0.9",
                "end:1 SPAN Bob second"
            ]
        );
    }

    #[test]
    fn desktop_showing_captions_draw_over_the_video() {
        if host_lacks_codecs() {
            return;
        }
        let mut resources = ceri_engine::ResourceBundle::default();
        let page = br#"<style>body{margin:0;background:#fff}video{width:480px;height:270px;background:#08f;display:block;margin:20px}</style><video id="v" src="/clip.mp4"><track kind="captions" src="/c.vtt" default></video><video id="w" src="/clip.mp4" style="width:960px;height:360px"><track kind="captions" src="/c.vtt" default></video><video controls src="/clip.mp4" style="position:absolute;left:700px;top:0"><track kind="captions" src="/c.vtt" default></video><video src="/clip.mp4" style="position:absolute;left:1000px;top:290px;width:180px;height:320px"><track kind="captions" src="/c.vtt" default></video><script>
            let seeked = 0;
            for (const v of document.querySelectorAll('video')) {
                v.onseeked = () => { if (++seeked == 4) console.log('ready'); };
                v.onloadeddata = () => { v.currentTime = 0.5; };
            }
        </script>"#;
        resources
            .insert("/index.html", "text/html", page.to_vec())
            .unwrap();
        resources
            .insert(
                "/c.vtt",
                "text/vtt",
                b"WEBVTT\n\n00:00.000 --> 00:01.000\nHello captions\n".to_vec(),
            )
            .unwrap();
        resources
            .insert(
                "/clip.mp4",
                "video/mp4",
                include_bytes!("../tests/fixtures/fragmented.mp4").to_vec(),
            )
            .unwrap();
        let mut browser = crate::with_desktop_media(ceri_engine::Browser::new(resources))
            .with_fonts(std::rc::Rc::new(crate::custom::system_font_set()));
        browser.navigate("https://app.ceri.invalid/").unwrap();
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(60);
        let mut settled = 0;
        while settled < 10 {
            browser.pump().unwrap();
            browser.advance_time(16).unwrap();
            if browser.console_logs().iter().any(|l| l == "ready") {
                settled += 1;
            }
            assert!(
                std::time::Instant::now() < deadline,
                "{:?}",
                browser.console_logs()
            );
            std::thread::sleep(std::time::Duration::from_millis(5));
        }
        let canvas = browser
            .paint(ceri_engine::Size {
                width: 1280.0,
                height: 720.0,
            })
            .unwrap();
        let rgba = canvas.rgba_pixels();
        let dark = |x: usize, y: usize| rgba[(y * 1280 + x) * 4..][..3].iter().all(|&c| c <= 70);
        let white = |y: usize, from: usize, to: usize| {
            (from..to).any(|x| rgba[(y * 1280 + x) * 4..][..3].iter().all(|&c| c >= 240))
        };
        // edge's bands: rows 648 to 669 under the 360px video and 273 to 289 under the 270px one
        let band = |columns: std::ops::Range<usize>, rows: std::ops::Range<usize>| {
            // the clip itself has dark pixels above, so only the lowest run counts
            let hit = |y: &usize| columns.clone().any(|x| dark(x, *y));
            let bottom = rows.clone().rev().find(hit).unwrap();
            let top = (rows.start..=bottom).rev().take_while(hit).last().unwrap();
            (top, bottom)
        };
        assert_eq!(band(446..555, 600..672), (648, 669));
        assert_eq!(band(222..300, 240..292), (273, 289));
        // above ceri's control bar, and at 5% of a portrait box's width
        assert_eq!(band(900..980, 150..236), (215, 231));
        assert_eq!(band(1080..1100, 560..632), (619, 629));
        assert!(white(658, 446, 555) && white(282, 222, 300));
        assert!(!dark(430, 658) && !dark(570, 658));
    }

    fn play_media_page(resources: ceri_engine::ResourceBundle) -> (Vec<String>, f32) {
        use ceri_engine::{AudioDevice, AudioOutput, AudioRender, Browser};
        use std::{cell::RefCell, rc::Rc};

        #[derive(Default)]
        struct Tap(RefCell<Option<AudioRender>>);
        struct Output(u32);
        impl AudioOutput for Output {
            fn sample_rate(&self) -> u32 {
                self.0
            }
        }
        impl AudioDevice for Tap {
            fn open(
                &self,
                rate: Option<u32>,
                render: AudioRender,
            ) -> Result<Box<dyn AudioOutput>, String> {
                self.0.replace(Some(render));
                Ok(Box::new(Output(rate.unwrap())))
            }
        }

        let tap = Rc::new(Tap::default());
        let mut browser =
            crate::with_desktop_media(Browser::new(resources)).with_audio_device(tap.clone());
        browser.navigate("https://app.ceri.invalid/").unwrap();
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(60);
        let mut peak = 0.0_f32;
        loop {
            browser.pump().unwrap();
            browser.advance_time(16).unwrap();
            let logs = browser.console_logs();
            if let Some(render) = tap.0.borrow().as_ref() {
                let mut samples = [0.0; 768];
                render.render(&mut samples, 1);
                for sample in samples {
                    peak = peak.max(sample.abs());
                }
            }
            if logs.iter().any(|s| s.starts_with("end:")) {
                return (logs.to_vec(), peak);
            }
            assert!(
                std::time::Instant::now() < deadline
                    && !logs
                        .iter()
                        .any(|s| s.starts_with("Uncaught") || s.starts_with("failed:")),
                "split stream failed: {logs:?}"
            );
            std::thread::sleep(std::time::Duration::from_millis(16));
        }
    }

    #[test]
    fn vp8_vorbis_webm_decodes_both_tracks_across_partial_appends() {
        let bytes = include_bytes!("../tests/fixtures/vp8-vorbis.webm");
        let media = MediaSource::demux_bytes(bytes).unwrap();
        assert_eq!(media.video_chunks.len(), 10);
        assert!(media.audio_chunks.len() > 40);
        let mime = "video/webm; codecs=\"vp8, vorbis\"";
        let caps = DesktopVideo.codec_capabilities();
        if !caps.vp8 || !caps.vorbis {
            assert_eq!(DesktopVideo.can_play(mime), "");
            return;
        }
        assert_eq!(DesktopVideo.can_play(mime), "probably");
        let (logs, peak) = play_tracks(
            r#"
            const b = ms.addSourceBuffer('video/webm; codecs="vp8, vorbis"');
            b.onerror = () => console.log('failed:webm');
            const ctx = document.createElement('canvas').getContext('2d');
            const red = () => {
                ctx.drawImage(v, 0, 0);
                return ctx.getImageData(24, 16, 1, 1).data[0];
            };
            const parts = [video.subarray(0, 1000), video.subarray(1000, 5150), video.subarray(5150)];
            b.onupdateend = () => {
                if (parts.length) b.appendBuffer(parts.shift());
                else ms.endOfStream();
            };
            v.onloadeddata = () => {
                console.log('first:' + [v.videoWidth, v.videoHeight, red() > 180]);
                v.play();
            };
            v.onended = () => console.log('end:' + [
                b.buffered.length, Math.abs(b.buffered.end(0) - 1) < 0.03, red() < 55,
                v.currentTime === ms.duration
            ]);
            b.appendBuffer(parts.shift());
            "#,
            bytes,
            &[],
        );
        assert_eq!(logs, ["first:64,48,true", "end:1,true,true,true"]);
        assert!(peak > 0.08, "missing Vorbis tone: {peak}");
    }

    #[test]
    fn desktop_media_source_streams_webm_across_a_video_gap() {
        let caps = DesktopVideo.codec_capabilities();
        if !caps.vp9 || !caps.opus {
            assert_eq!(
                DesktopVideo.can_play("video/webm; codecs=\"vp9, opus\""),
                ""
            );
            return;
        }
        // inside the first cluster's id, then where the second starts
        let (width, first, second) = match cfg!(target_os = "macos") {
            true => (128, 365, 2874),
            false => (64, 556, 1993),
        };
        let script = r#"
            const a = ms.addSourceBuffer('audio/webm; codecs="opus"');
            const b = ms.addSourceBuffer('video/webm; codecs="vp9"');
            a.onerror = () => console.log('failed:opus');
            b.onerror = () => console.log('failed:vp9');
            const ctx = document.createElement('canvas').getContext('2d');
            const red = () => {
                ctx.drawImage(v, 0, 0);
                return ctx.getImageData(RED_X, RED_Y, 1, 1).data[0];
            };
            let part = 0;
            b.onupdateend = () => {
                if (++part === 1) b.appendBuffer(video.subarray(FIRST, SECOND));
                else if (part === 3) ms.endOfStream();
            };
            v.onloadeddata = () => {
                console.log('first:' + [v.videoWidth, v.buffered.end(0), red() > 180]);
                v.play();
            };
            v.onwaiting = () => {
                if (part !== 2 || v.currentTime < 0.39) return;
                console.log('gap:' + [v.currentTime, v.ended, v.paused]);
                b.appendBuffer(video.subarray(SECOND));
            };
            v.onended = () => console.log('end:' + [
                ms.activeSourceBuffers.length, b.buffered.end(0), Math.abs(a.buffered.end(0) - 1) < 0.002,
                red() < 55, v.currentTime === ms.duration
            ]);
            a.appendBuffer(audio);
            b.appendBuffer(video.subarray(0, FIRST));
        "#
        .replace("RED_X", &(width * 12 / 64).to_string())
        .replace("RED_Y", &(width * 41 / 64).to_string())
        .replace("FIRST", &first.to_string())
        .replace("SECOND", &second.to_string());
        let (logs, peak) = play_tracks(
            &script,
            STREAM_VIDEO,
            include_bytes!("../tests/fixtures/stream-audio.webm"),
        );
        assert_eq!(
            logs,
            [
                &format!("first:{width},0.4,true"),
                "gap:0.4,false,false",
                "end:2,1,true,true,true"
            ]
        );
        assert!(peak > 0.1, "no decoded Opus after the gap: {peak}");
    }

    #[test]
    fn desktop_hls_transport_stream_decodes_video_and_sound_across_byte_ranges() {
        if host_lacks_codecs() {
            return;
        }
        let mut resources = ceri_engine::ResourceBundle::default();
        let html = br#"<video id="v"></video><script>
            const v = document.getElementById('v');
            const ctx = document.createElement('canvas').getContext('2d');
            function red() {
                ctx.drawImage(v, 0, 0);
                return ctx.getImageData(20, 20, 1, 1).data[0];
            }
            v.onerror = () => console.log('failed:' + v.error.code);
            v.onloadeddata = () => {
                console.log('start:' + [v.videoWidth, v.videoHeight, red() > 180]);
                v.play();
            };
            v.onended = () => console.log('end:' + [v.duration, v.currentTime, red() < 45, v.buffered.length]);
            v.src = '/playlist.m3u8';
        </script>"#;
        let list = b"#EXTM3U\n#EXT-X-TARGETDURATION:1\n#EXTINF:0.5,\n#EXT-X-BYTERANGE:3948@0\nclip.ts\n#EXTINF:0.5,\n#EXT-X-BYTERANGE:4700\nclip.ts\n#EXT-X-ENDLIST";
        resources
            .insert("/index.html", "text/html", html.to_vec())
            .unwrap();
        resources
            .insert(
                "/playlist.m3u8",
                "application/vnd.apple.mpegurl",
                list.to_vec(),
            )
            .unwrap();
        resources
            .insert(
                "/clip.ts",
                "video/mp2t",
                include_bytes!("../tests/fixtures/transport.ts").to_vec(),
            )
            .unwrap();
        let (logs, peak) = play_media_page(resources);
        assert_eq!(logs, ["start:64,48,true", "end:1,1,true,1"]);
        assert!(peak > 0.06, "missing AAC tone: {peak}");
    }

    #[test]
    fn desktop_hls_keeps_the_seek_target_and_sound_when_a_variant_breaks() {
        if host_lacks_codecs() {
            return;
        }
        let mut resources = ceri_engine::ResourceBundle::default();
        let page = br#"<video id="v"></video><script>
            const v = document.getElementById('v');
            const ctx = document.createElement('canvas').getContext('2d');
            v.onerror = () => console.log('failed:' + v.error.code);
            v.onloadeddata = () => {
                console.log('start:' + v.buffered.end(0));
                v.currentTime = 0.7;
            };
            v.onseeking = () => console.log('seek');
            v.onseeked = () => {
                ctx.drawImage(v, 0, 0);
                console.log('landed:' + [v.currentTime, ctx.getImageData(20, 20, 1, 1).data[2] > 180]);
                v.play();
            };
            v.onended = () => console.log('end:' + v.currentTime);
            v.src = '/main.m3u8';
        </script>"#;
        let master = "#EXTM3U\n#EXT-X-STREAM-INF:BANDWIDTH=200000\nfirst.m3u8\n#EXT-X-STREAM-INF:BANDWIDTH=100000\nbackup.m3u8";
        let first = "#EXTM3U\n#EXT-X-TARGETDURATION:1\n#EXTINF:0.5,\n#EXT-X-BYTERANGE:3948@0\nclip.ts\n#EXT-X-DISCONTINUITY\n#EXTINF:0.5,\nmissing.ts\n#EXT-X-ENDLIST";
        let backup = first.replace("missing.ts", "#EXT-X-BYTERANGE:4700@3948\nclip.ts");
        resources
            .insert("/index.html", "text/html", page.to_vec())
            .unwrap();
        for (path, list) in [
            ("/main.m3u8", master),
            ("/first.m3u8", first),
            ("/backup.m3u8", &backup),
        ] {
            resources
                .insert(
                    path,
                    "application/vnd.apple.mpegurl",
                    list.as_bytes().to_vec(),
                )
                .unwrap();
        }
        resources
            .insert(
                "/clip.ts",
                "video/mp2t",
                include_bytes!("../tests/fixtures/transport.ts").to_vec(),
            )
            .unwrap();
        let (logs, peak) = play_media_page(resources);
        assert_eq!(logs, ["start:0.5", "seek", "landed:0.7,true", "end:1"]);
        assert!(peak > 0.06, "missing AAC tone after switching: {peak}");
    }

    #[test]
    fn desktop_hls_decrypts_aes_128_segments_with_given_and_sequence_ivs() {
        if host_lacks_codecs() {
            return;
        }
        let mut resources = ceri_engine::ResourceBundle::default();
        let page = br#"<video id="v"></video><script>
            const v = document.getElementById('v');
            const ctx = document.createElement('canvas').getContext('2d');
            v.onerror = () => console.log('failed:' + v.error.code);
            v.onloadeddata = () => {
                console.log('start:' + v.buffered.end(0));
                v.currentTime = 0.7;
            };
            v.onseeked = () => {
                ctx.drawImage(v, 0, 0);
                console.log('landed:' + [v.currentTime, ctx.getImageData(20, 20, 1, 1).data[2] > 180]);
                v.play();
            };
            v.onended = () => console.log('end:' + v.currentTime);
            v.src = '/index.m3u8';
        </script>"#;
        // the first segment carries its iv and the second takes media sequence number 8
        let list = "#EXTM3U\n#EXT-X-TARGETDURATION:1\n#EXT-X-MEDIA-SEQUENCE:7\n#EXT-X-KEY:METHOD=AES-128,URI=\"clip.key\",IV=0xabcd\n#EXTINF:0.5,\na.ts\n#EXT-X-KEY:METHOD=AES-128,URI=\"clip.key\"\n#EXTINF:0.5,\nb.ts\n#EXT-X-ENDLIST";
        resources
            .insert("/index.html", "text/html", page.to_vec())
            .unwrap();
        resources
            .insert(
                "/index.m3u8",
                "application/vnd.apple.mpegurl",
                list.as_bytes().to_vec(),
            )
            .unwrap();
        resources
            .insert(
                "/clip.key",
                "application/octet-stream",
                (0..16).collect::<Vec<u8>>(),
            )
            .unwrap();
        for (path, bytes) in [
            (
                "/a.ts",
                &include_bytes!("../tests/fixtures/transport-aes-0.ts")[..],
            ),
            (
                "/b.ts",
                &include_bytes!("../tests/fixtures/transport-aes-1.ts")[..],
            ),
        ] {
            resources
                .insert(path, "video/mp2t", bytes.to_vec())
                .unwrap();
        }
        let (logs, peak) = play_media_page(resources);
        assert!(logs[0].starts_with("start:"), "{logs:?}");
        assert_eq!(logs[1..], ["landed:0.7,true", "end:1"]);
        assert!(peak > 0.06, "missing AAC tone from decrypted audio: {peak}");
    }

    #[test]
    fn desktop_hls_restarts_the_transport_clock_and_sound_at_a_discontinuity() {
        if host_lacks_codecs() {
            return;
        }
        let mut resources = ceri_engine::ResourceBundle::default();
        let html = br#"<video id="v" muted></video><script>
            const v = document.getElementById('v');
            const ctx = document.createElement('canvas').getContext('2d');
            v.onerror = () => console.log('failed:' + v.error.code);
            v.onseeking = () => console.log('failed:unexpected seek');
            v.onloadeddata = () => v.play();
            v.ontimeupdate = () => { if (v.currentTime >= 1) v.muted = false; };
            v.onended = () => {
                ctx.drawImage(v, 0, 0);
                const blue = ctx.getImageData(20, 20, 1, 1).data[2];
                console.log('end:' + [v.duration, v.currentTime, blue > 180, v.buffered.start(0)]);
            };
            v.src = '/playlist.m3u8';
        </script>"#;
        let clip = "#EXTINF:0.5,\n#EXT-X-BYTERANGE:3948@0\nclip.ts\n#EXTINF:0.5,\n#EXT-X-BYTERANGE:4700\nclip.ts\n";
        let list = format!(
            "#EXTM3U\n#EXT-X-TARGETDURATION:1\n{clip}#EXT-X-DISCONTINUITY\n{clip}#EXT-X-ENDLIST"
        );
        resources
            .insert("/index.html", "text/html", html.to_vec())
            .unwrap();
        resources
            .insert(
                "/playlist.m3u8",
                "application/vnd.apple.mpegurl",
                list.into_bytes(),
            )
            .unwrap();
        resources
            .insert(
                "/clip.ts",
                "video/mp2t",
                include_bytes!("../tests/fixtures/transport.ts").to_vec(),
            )
            .unwrap();
        let (logs, peak) = play_media_page(resources);
        assert_eq!(logs, ["end:2,2,true,1"]);
        assert!(peak > 0.06, "missing second clip's AAC tone: {peak}");
    }

    #[test]
    fn desktop_live_hls_resumes_after_an_unchanged_playlist_and_stops_polling() {
        use ceri_engine::{
            AppUrl, Browser, NavigationError, Resource, ResourceBundle, ResourceProvider,
        };
        use std::{cell::Cell, rc::Rc};

        if host_lacks_codecs() {
            return;
        }
        #[derive(Default)]
        struct Stream(Cell<usize>);
        impl ResourceProvider for Stream {
            fn provide(&self, url: &AppUrl) -> Result<Option<Resource>, NavigationError> {
                let clip = include_bytes!("../tests/fixtures/fragmented.mp4");
                let resource = match url.path() {
                    "/live.m3u8" => {
                        let count = self.0.get() + 1;
                        self.0.set(count);
                        let mut text = String::from(
                            "#EXTM3U\n#EXT-X-TARGETDURATION:1\n#EXT-X-MEDIA-SEQUENCE:33\n#EXT-X-MAP:URI=\"init.mp4\"\n#EXTINF:0.4,\nfirst.m4s\n",
                        );
                        if count >= 3 {
                            text.push_str("#EXTINF:0.6,\nlast.m4s\n#EXT-X-ENDLIST\n");
                        }
                        Resource::new("application/vnd.apple.mpegurl", text.into_bytes())
                    }
                    "/init.mp4" => Resource::new("video/mp4", clip[..742].to_vec()),
                    "/first.m4s" => Resource::new("video/mp4", clip[742..1857].to_vec()),
                    "/last.m4s" => Resource::new("video/mp4", clip[1857..2775].to_vec()),
                    _ => return Ok(None),
                };
                Ok(Some(resource))
            }
        }

        let mut resources = ResourceBundle::default();
        let html = br#"<video id="v" muted></video><script>
            const v = document.getElementById('v');
            const ctx = document.createElement('canvas').getContext('2d');
            v.onerror = () => console.log('failed:' + v.error.code);
            v.onloadedmetadata = () => console.log('start:' + [v.duration, v.seekable.end(0)]);
            v.onloadeddata = () => v.play();
            v.onwaiting = () => { if (v.currentTime > 0) console.log('wait:' + v.currentTime); };
            v.ondurationchange = () => { if (Number.isFinite(v.duration)) console.log('duration:' + v.duration); };
            v.onended = () => {
                ctx.drawImage(v, 0, 0);
                console.log('end:' + [v.currentTime, v.seekable.end(0), ctx.getImageData(12, 41, 1, 1).data[0] < 45]);
            };
            v.src = '/live.m3u8';
        </script>"#;
        resources
            .insert("/index.html", "text/html", html.to_vec())
            .unwrap();
        let stream = Rc::new(Stream::default());
        let mut browser =
            crate::with_desktop_media(Browser::with_resource_provider(resources, stream.clone()));
        browser.navigate("https://app.ceri.invalid/").unwrap();
        browser.advance_time(0).unwrap();
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(60);
        let mut loads = Vec::new();
        let mut elapsed = 0u64;
        loop {
            browser.pump().unwrap();
            if loads.len() < stream.0.get() {
                loads.push(elapsed);
            }
            let logs = browser.console_logs();
            if logs.iter().any(|s| s.starts_with("end:")) {
                assert_eq!(
                    logs,
                    [
                        "start:Infinity,0.4",
                        "wait:0.4",
                        "duration:1",
                        "end:1,1,true"
                    ]
                );
                break;
            }
            assert!(
                std::time::Instant::now() < deadline
                    && !logs
                        .iter()
                        .any(|s| s.starts_with("failed:") || s.starts_with("Uncaught")),
                "{logs:?}"
            );
            // the decoder opens in real time, so the page's clock starts once it has
            let step = if logs.is_empty() { 0 } else { 16 };
            elapsed += step;
            browser.advance_time(step).unwrap();
            std::thread::sleep(std::time::Duration::from_millis(8));
        }
        assert_eq!(loads.len(), 3);
        assert!((1000..=1016).contains(&loads[1]), "{loads:?}");
        assert!((500..=532).contains(&(loads[2] - loads[1])), "{loads:?}");
        browser.advance_time(3000).unwrap();
        browser.pump().unwrap();
        assert_eq!(stream.0.get(), 3);
    }

    #[test]
    fn desktop_hls_plays_the_default_audio_group_on_the_video_clock() {
        if host_lacks_codecs() {
            return;
        }
        let mut resources = ceri_engine::ResourceBundle::default();
        let page = br#"<video id="v"></video><script>
            const v = document.getElementById('v');
            const ctx = document.createElement('canvas').getContext('2d');
            function red() {
                ctx.drawImage(v, 0, 0);
                return ctx.getImageData(12, 41, 1, 1).data[0];
            }
            v.onerror = () => console.log('failed:' + v.error.code);
            v.onloadeddata = () => {
                console.log('start:' + [v.videoWidth, red() > 180]);
                v.play();
            };
            v.onended = () => console.log('end:' + [
                red() < 45, v.currentTime === v.duration, v.duration.toFixed(5),
                v.buffered.length, v.buffered.end(0).toFixed(5)
            ]);
            v.src = '/main.m3u8';
        </script>"#;
        resources
            .insert("/index.html", "text/html", page.to_vec())
            .unwrap();
        let mime = "application/vnd.apple.mpegurl";
        resources.insert("/main.m3u8", mime, br#"#EXTM3U
#EXT-X-STREAM-INF:BANDWIDTH=200000,AUDIO="tracks",CODECS="avc1.42E01E,mp4a.40.2"
video/index.m3u8
#EXT-X-MEDIA:TYPE=AUDIO,GROUP-ID="tracks",NAME="Other",URI="unused.m3u8"
#EXT-X-MEDIA:TYPE=AUDIO,GROUP-ID="tracks",NAME="Main",DEFAULT=YES,AUTOSELECT=YES,URI="sound/index.m3u8"
"#.to_vec()).unwrap();
        resources
            .insert(
                "/video/index.m3u8",
                mime,
                br#"#EXTM3U
#EXT-X-TARGETDURATION:1
#EXT-X-MAP:URI="clip.mp4",BYTERANGE="742@0"
#EXTINF:0.4,
#EXT-X-BYTERANGE:1115@742
clip.mp4
#EXTINF:0.6,
#EXT-X-BYTERANGE:918
clip.mp4
#EXT-X-ENDLIST
"#
                .to_vec(),
            )
            .unwrap();
        resources
            .insert(
                "/sound/index.m3u8",
                mime,
                br#"#EXTM3U
#EXT-X-TARGETDURATION:1
#EXT-X-MAP:URI="clip.mp4",BYTERANGE="729@0"
#EXTINF:0.405333,
#EXT-X-BYTERANGE:277@729
clip.mp4
#EXTINF:0.405333,
#EXT-X-BYTERANGE:1650
clip.mp4
#EXTINF:0.210667,
#EXT-X-BYTERANGE:890
clip.mp4
#EXT-X-ENDLIST
"#
                .to_vec(),
            )
            .unwrap();
        resources
            .insert(
                "/video/clip.mp4",
                "video/mp4",
                include_bytes!("../tests/fixtures/fragmented.mp4").to_vec(),
            )
            .unwrap();
        resources
            .insert(
                "/sound/clip.mp4",
                "audio/mp4",
                include_bytes!("../tests/fixtures/fragmented-audio.mp4").to_vec(),
            )
            .unwrap();
        let (logs, peak) = play_media_page(resources);
        assert_eq!(logs, ["start:64,true", "end:true,true,1.02133,1,1.02133"]);
        assert!(peak > 0.1, "no decoded audio from the group: {peak}");
    }

    #[test]
    fn desktop_media_source_keeps_separate_audio_and_video_on_one_clock() {
        if host_lacks_codecs() {
            assert!(!DesktopVideo.codec_capabilities().h264);
            return;
        }
        let (logs, peak) = play_split_stream(
            r#"
            const ctx = document.createElement('canvas').getContext('2d');
            const red = () => {
                ctx.drawImage(v, 0, 0);
                return ctx.getImageData(12, 41, 1, 1).data[0];
            };
            const a = ms.addSourceBuffer('audio/mp4; codecs="mp4a.40.2"');
            const b = ms.addSourceBuffer('video/mp4; codecs="avc1.42E01E"');
            let sent = false;
            a.onupdateend = () => {
                console.log('audio:' + [v.readyState, ms.activeSourceBuffers.length, a.buffered.end(0) > 1]);
                b.appendBuffer(video.subarray(0, 1857));
            };
            b.onupdateend = () => {
                if (sent) ms.endOfStream();
            };
            v.onloadedmetadata = () => console.log('metadata:' + [ms.activeSourceBuffers.length, v.videoWidth]);
            v.onloadeddata = () => {
                console.log('ready:' + [v.buffered.end(0), b.buffered.end(0), red() > 180]);
                v.play();
            };
            v.onwaiting = () => {
                if (v.currentTime < 0.39 || sent) return;
                sent = true;
                console.log('gap:' + [v.currentTime, v.ended, v.paused]);
                b.appendBuffer(video.subarray(1857));
            };
            v.onended = () => console.log('end:' + [
                red() < 45, b.buffered.end(0), v.buffered.end(0) === a.buffered.end(0),
                v.currentTime === a.buffered.end(0), ms.readyState
            ]);
            a.appendBuffer(audio);
        "#,
        );
        assert_eq!(
            logs,
            [
                "audio:0,1,true",
                "metadata:2,64",
                "ready:0.4,0.4,true",
                "gap:0.4,false,false",
                "end:true,1,true,true,ended"
            ]
        );
        assert!(peak > 0.1, "no decoded audio after the gap: {peak}");
    }

    #[test]
    fn desktop_media_source_removes_and_refills_a_playback_gap() {
        if host_lacks_codecs() {
            assert!(!DesktopVideo.codec_capabilities().h264);
            return;
        }
        let (logs, peak) = play_split_stream(
            r#"
            const a = ms.addSourceBuffer('audio/mp4; codecs="mp4a.40.2"');
            const b = ms.addSourceBuffer('video/mp4; codecs="avc1.42E01E"');
            let phase = 0, original;
            b.onupdateend = () => {
                if (phase === 1) {
                    const ranges = b.buffered;
                    console.log('trim:' + [original.length, original.end(0), ranges.length,
                        ranges.start(0), ranges.end(0), ranges.start(1), ranges.end(1),
                        v.buffered.length, v.buffered.start(1), a.buffered.length]);
                    v.play();
                } else if (phase === 2) {
                    console.log('fill:' + [b.buffered.length, b.buffered.end(0)]);
                    ms.endOfStream();
                }
            };
            v.onloadeddata = () => {
                original = b.buffered;
                phase = 1;
                b.remove(0.4, 0.6);
            };
            v.onwaiting = () => {
                if (v.currentTime < 0.39 || phase !== 1) return;
                console.log('wait:' + [v.currentTime, v.ended, v.paused]);
                phase = 2;
                b.appendBuffer(video.subarray(1857, 2367));
            };
            v.onended = () => {
                const ctx = document.createElement('canvas').getContext('2d');
                ctx.drawImage(v, 0, 0);
                console.log('end:' + [ctx.getImageData(12, 41, 1, 1).data[0] < 45,
                    v.currentTime === a.buffered.end(0)]);
            };
            a.appendBuffer(audio);
            b.appendBuffer(video);
        "#,
        );
        assert_eq!(
            logs,
            [
                "trim:1,1,2,0,0.4,0.8,1,2,0.8,1",
                "wait:0.4,false,false",
                "fill:1,1",
                "end:true,true"
            ]
        );
        assert!(peak > 0.1, "no sound after refilling the gap: {peak}");
    }

    #[test]
    fn desktop_media_source_adds_video_late_then_releases_the_longer_audio_track() {
        if host_lacks_codecs() {
            assert!(!DesktopVideo.codec_capabilities().h264);
            return;
        }
        let (logs, _) = play_split_stream(
            r#"
            const a = ms.addSourceBuffer('audio/mp4; codecs="mp4a.40.2"');
            const active = ms.activeSourceBuffers;
            let waited = false;
            v.onwaiting = () => { waited = !v.paused; };
            v.onloadeddata = () => {
                console.log('audio:' + [active.length, v.videoWidth]);
                v.play();
                const b = ms.addSourceBuffer('video/mp4; codecs="avc1.42E01E"');
                b.onupdateend = () => {
                    ms.endOfStream();
                    ms.removeSourceBuffer(a);
                    console.log('video:' + [active.length, active[0] === b, v.buffered.end(0)]);
                };
                b.appendBuffer(video);
            };
            v.onended = () => console.log('end:' + [waited, v.videoWidth, v.videoHeight, v.currentTime === ms.duration]);
            a.appendBuffer(audio);
        "#,
        );
        assert_eq!(logs, ["audio:1,0", "video:1,true,1", "end:true,64,48,true"]);
    }

    #[test]
    fn a_seek_decodes_on_from_at_or_before_its_target() {
        let body = std::fs::read(reel()).expect("the fixture should read");
        let mut reader = DesktopVideo
            .open(&MediaSource::Bytes {
                body: body.into(),
                mime_type: "video/mp4".to_string(),
            })
            .expect("the fixture should open from memory");
        reader.seek(0.7).expect("the seek should land");
        let mut times = Vec::new();
        while let Some(frame) = reader.read().expect("frames should decode") {
            times.push(frame.time);
        }
        let near = |target: f64| times.iter().any(|time| (time - target).abs() < 0.01);
        assert!(times[0] <= 0.71 && near(0.7) && near(0.9), "{times:?}");
        assert!((times[times.len() - 1] - 0.9).abs() < 0.01, "{times:?}");
    }

    #[test]
    fn anamorphic_pixels_stretch_the_natural_size() {
        use super::nv12::natural_size;

        assert_eq!(natural_size(720, 480, (32, 27)), (853, 480));
        assert_eq!(natural_size(720, 480, (8, 9)), (720, 540));
        assert_eq!(natural_size(64, 32, (0, 0)), (64, 32));
    }

    #[cfg(target_os = "windows")]
    #[test]
    fn gpu_frames_match_the_software_decoders() {
        use super::platform::{Reader, gpu};
        use ceri_engine::VideoReader;

        let Some(gpu) = gpu() else {
            return;
        };
        let frames = |gpu| {
            let mut reader =
                Reader::open_on(&MediaSource::File(reel()), gpu).expect("the fixture should open");
            std::iter::from_fn(|| reader.read().expect("frames should decode"))
                .map(|frame| (frame.time, rows(frame)))
                .collect::<Vec<_>>()
        };
        let (hardware, software) = (frames(Some(gpu)), frames(None));
        assert_eq!(hardware.len(), software.len());
        for ((time, gpu), (expected, cpu)) in hardware.iter().zip(&software) {
            assert!((time - expected).abs() < 1e-6, "{time} {expected}");
            // rgb32 leaves alpha undefined, the engine reads only the colour
            let apart = gpu
                .as_chunks::<4>()
                .0
                .iter()
                .zip(cpu.as_chunks::<4>().0)
                .flat_map(|(a, b)| (0..3).map(|channel| a[channel].abs_diff(b[channel])))
                .max()
                .unwrap_or(u8::MAX);
            assert!(apart <= 2, "{time}: {apart}");
        }
    }

    #[cfg(target_os = "windows")]
    #[test]
    fn a_streams_frames_stay_on_the_gpu_and_match_the_software_decoder() {
        let bytes = std::fs::read(reel()).expect("the fixture should be there");
        let media = MediaSource::demux_bytes(&bytes).expect("the fixture should demux");
        let config = media.video_config.expect("the fixture has pictures");
        let decode = |mut decoder: Box<dyn ceri_engine::VideoPacketDecoder>| {
            let mut frames = Vec::new();
            for chunk in &media.video_chunks {
                frames.extend(decoder.decode(chunk).expect("a chunk should decode"));
            }
            frames.extend(decoder.flush().expect("the rest should come out"));
            frames
        };
        let shown = decode(DesktopVideo.open_playback_decoder(&config).unwrap());
        let plain = decode(DesktopVideo.open_video_decoder(&config).unwrap());
        assert!(plain.iter().all(|frame| frame.frame.surface.is_none()));
        let aware = super::platform::gpu().is_some();
        assert!(shown.iter().all(|frame| frame.frame.surface.is_some()) || !aware);
        assert_eq!(shown.len(), plain.len());
        for (gpu, cpu) in shown.into_iter().zip(plain) {
            assert_eq!(gpu.timestamp_us, cpu.timestamp_us);
            let (gpu, cpu) = (rows(gpu.frame), rows(cpu.frame));
            let apart = (gpu.iter().zip(&cpu))
                .enumerate()
                .filter(|(at, _)| at % 4 != 3);
            let apart = apart.map(|(_, (a, b))| a.abs_diff(*b)).max();
            assert!(apart <= Some(2), "{apart:?}");
        }
    }

    #[cfg(target_os = "windows")]
    #[test]
    fn software_reader_upgrades_mid_stream_to_gpu_without_dropping_frames() {
        use super::platform::{Reader, gpu};
        use ceri_engine::VideoReader;

        if gpu().is_none() {
            return;
        }
        let mut reader =
            Reader::open_upgradable(&MediaSource::File(reel())).expect("the fixture should open");
        let mut times = Vec::new();
        let mut gpu_frames = 0usize;
        let mut cpu_frames = 0usize;
        while let Some(frame) = reader.read().expect("frames should decode") {
            if frame.surface.is_some() {
                gpu_frames += 1;
            } else {
                cpu_frames += 1;
            }
            times.push(frame.time);
        }
        assert_eq!(times.len(), 10, "{times:?}");
        assert_eq!(cpu_frames, 1, "first frame comes immediately from software");
        assert_eq!(gpu_frames, 9, "remaining frames upgrade seamlessly to gpu");
        for (index, time) in times.iter().enumerate() {
            assert!((time - index as f64 / 10.0).abs() < 0.01, "{times:?}");
        }
    }

    // ten 256x144 frames of hevc main10 in bt.2100 pq, eight upright bands 32 wide at 10-bit
    // luma 118, 195, 333, 509, 572, 635, 722 and 854: 0.1, 1, 10, 100, 203, 400, 1000 and
    // 4000 nits
    #[cfg(target_os = "windows")]
    #[test]
    fn hdr_frames_tone_map_to_sdr_as_chromium_does() {
        use super::platform::{Reader, gpu};
        use ceri_engine::VideoReader;

        let Some(gpu) = gpu() else {
            return;
        };
        let pq = MediaSource::File(
            [env!("CARGO_MANIFEST_DIR"), "tests", "fixtures", "pq.mp4"]
                .iter()
                .collect(),
        );
        let Ok(mut reader) = Reader::open_on(&pq, Some(gpu)) else {
            // windows decodes hevc only with its video extension installed
            assert!(
                Reader::open_on(&pq, None).is_err(),
                "hevc decodes off the gpu only"
            );
            return;
        };
        let mut surface = || {
            let frame = reader
                .read()
                .expect("frames should decode")
                .expect("a frame");
            frame.surface.expect("a gpu frame comes as a surface")
        };
        let sdr = surface();
        assert!(!sdr.hdr10());
        sdr.show_hdr(true);
        let hdr = surface();
        assert!(
            hdr.hdr10(),
            "a pq source on a gpu that maps it hands over hdr10"
        );
        let bands = |bgra: Vec<u8>| -> Vec<[u8; 3]> {
            (0..8)
                .map(|band| {
                    let at = (72 * 256 + band * 32 + 16) * 4;
                    [bgra[at + 2], bgra[at + 1], bgra[at]]
                })
                .collect()
        };
        // edge reads the same bands back through a canvas as these, give or take its rounding
        let chromium = [1, 8, 45, 135, 185, 223, 254, 255];
        for picture in [sdr, hdr] {
            let read = bands(picture.read().expect("a picture reads back"));
            let near = read.iter().zip(chromium).all(|(band, expected)| {
                band.iter().all(|&channel| channel.abs_diff(expected) <= 4)
            });
            assert!(near, "hdr10 {}: {read:?}", picture.hdr10());
        }
    }

    #[test]
    fn an_edit_list_moves_pictures_back_to_zero() {
        let source = |body: &[u8]| MediaSource::Bytes {
            body: body.to_vec().into(),
            mime_type: "video/mp4".to_string(),
        };
        let reel = std::fs::read(reel()).expect("the fixture should read");
        let edited = std::fs::read(
            [
                env!("CARGO_MANIFEST_DIR"),
                "tests",
                "fixtures",
                "edited.mp4",
            ]
            .iter()
            .collect::<PathBuf>(),
        )
        .expect("the fixture should read");
        let shift = super::mp4::edit_shift(&super::mp4::headers(&source(&edited)), b"vide")
            .expect("the file has an edit list");
        assert!((shift + 2.0 / 30.0).abs() < 1e-6, "{shift}");
        if cfg!(target_os = "windows") {
            assert_eq!(
                super::mp4::edit_shift(&super::mp4::headers(&source(&reel)), b"vide"),
                Some(0.0)
            );
            let mut reader = DesktopVideo
                .open(&source(&edited))
                .expect("the fixture should open");
            let first = reader
                .read()
                .expect("frames should decode")
                .expect("a frame");
            assert!(first.time.abs() < 1e-6, "{}", first.time);
        }
        assert_eq!(
            super::mp4::edit_shift(
                &super::mp4::headers(&source(b"\x1a\x45\xdf\xa3 not a movie")),
                b"vide"
            ),
            None
        );
    }

    // a second of the reel's first ten pictures at 64x48 in fragments of four, four and two
    #[test]
    fn a_fragmented_movie_lasts_to_its_last_fragments_end() {
        let fragmented = MediaSource::File(
            [
                env!("CARGO_MANIFEST_DIR"),
                "tests",
                "fixtures",
                "fragmented.mp4",
            ]
            .iter()
            .collect(),
        );
        let headers = super::mp4::headers(&fragmented);
        assert_eq!(super::mp4::fragmented_end(&headers, b"vide"), Some(1.0));
        assert_eq!(super::mp4::fragmented_end(&headers, b"soun"), None);
        let plain = super::mp4::headers(&MediaSource::File(reel()));
        assert_eq!(super::mp4::fragmented_end(&plain, b"vide"), None);
        if cfg!(target_os = "windows") {
            let duration = DesktopVideo
                .open(&fragmented)
                .expect("the fixture should open")
                .info()
                .duration;
            assert!((duration - 1.0).abs() < 1e-6, "{duration}");
        }
    }

    // the linux host decodes and encodes through the ffmpeg 7 libraries, which a machine may
    // not have; windows and macos bring their codecs with the system
    fn host_lacks_codecs() -> bool {
        #[cfg(all(target_os = "linux", target_pointer_width = "64"))]
        return !super::platform::ffmpeg::available();
        #[cfg(not(all(target_os = "linux", target_pointer_width = "64")))]
        false
    }

    #[test]
    fn can_play_type_probes_codecs_and_answers_maybe_for_bare_containers() {
        if host_lacks_codecs() {
            return;
        }
        let caps = DesktopVideo.codec_capabilities();
        assert!(caps.h264, "host decoder must expose h264 capability");
        assert!(caps.aac, "host decoder must expose aac capability");
        assert_eq!(
            DesktopVideo.can_play("video/mp4; codecs=\"avc1.42E01E\""),
            "probably"
        );
        assert_eq!(
            DesktopVideo.can_play("video/mp4; codecs=\"avc1.42E01E, mp4a.40.2\""),
            "probably"
        );
        assert_eq!(
            DesktopVideo.can_play("video/webm; codecs=\"vp09.00.10.08\""),
            if caps.vp9 { "probably" } else { "" }
        );
        assert_eq!(
            DesktopVideo.can_play("video/mp4; codecs=\"av01.0.04M.08\""),
            if caps.av1 { "probably" } else { "" }
        );
        assert_eq!(
            DesktopVideo.can_play("audio/webm; codecs=\"opus\""),
            if caps.opus { "probably" } else { "" }
        );
        assert_eq!(DesktopVideo.can_play("video/mp4; codecs=\"bogus99\""), "");
        assert_eq!(
            DesktopVideo.can_play("video/webm; codecs=\"avc1.42E01E\""),
            ""
        );
        assert_eq!(DesktopVideo.can_play("VIDEO/WEBM"), "maybe");
        assert_eq!(DesktopVideo.can_play("audio/mpeg"), "maybe");
        assert_eq!(DesktopVideo.can_play("video/x-unknown"), "");
    }

    #[test]
    fn webcodecs_queue_probes_capabilities_and_decodes_real_h264_chunks() {
        if host_lacks_codecs() {
            return;
        }
        use ceri_engine::{
            DecoderQueueState, EncodedChunkKind, EncodedVideoChunk, HardwareAcceleration,
            MediaCodec, VideoDecoderConfig, VideoDecoderQueue,
        };
        use std::sync::Arc;
        use std::time::Duration;

        fn boxes(mut data: &[u8]) -> Vec<(&[u8], &[u8])> {
            let mut out = Vec::new();
            while data.len() >= 8 {
                let raw_size = u32::from_be_bytes(data[..4].try_into().unwrap()) as usize;
                let (size, header) = if raw_size == 1 && data.len() >= 16 {
                    (
                        u64::from_be_bytes(data[8..16].try_into().unwrap()) as usize,
                        16,
                    )
                } else if raw_size == 0 {
                    (data.len(), 8)
                } else {
                    (raw_size, 8)
                };
                if size < header || size > data.len() {
                    break;
                }
                out.push((&data[4..8], &data[header..size]));
                data = &data[size..];
            }
            out
        }

        fn find_box<'a>(data: &'a [u8], tag: &[u8; 4]) -> Option<&'a [u8]> {
            boxes(data)
                .into_iter()
                .find(|(k, _)| *k == tag)
                .map(|(_, b)| b)
        }

        let reel_mp4: PathBuf = [env!("CARGO_MANIFEST_DIR"), "tests", "fixtures", "reel.mp4"]
            .iter()
            .collect();
        let mp4 = std::fs::read(reel_mp4).expect("read reel.mp4");
        let moov = find_box(&mp4, b"moov").expect("moov");
        let vide_trak = boxes(moov)
            .into_iter()
            .filter(|(k, _)| *k == b"trak")
            .find_map(|(_, trak)| {
                let mdia = find_box(trak, b"mdia")?;
                let hdlr = find_box(mdia, b"hdlr")?;
                (hdlr.get(8..12) == Some(b"vide")).then_some(mdia)
            })
            .expect("video track");
        let stbl = find_box(find_box(vide_trak, b"minf").expect("minf"), b"stbl").expect("stbl");
        let stsd = find_box(stbl, b"stsd").expect("stsd");
        // fullbox header (4) + entry count (4), then avc1 box with 78-byte visual sample entry header
        let avc1 = find_box(&stsd[8..], b"avc1").expect("avc1 sample entry");
        let avcc = find_box(&avc1[78..], b"avcC").expect("avcC record");
        let stsz = find_box(stbl, b"stsz").expect("stsz");
        let fixed_size = u32::from_be_bytes(stsz[4..8].try_into().unwrap()) as usize;
        let sample_count = u32::from_be_bytes(stsz[8..12].try_into().unwrap()) as usize;
        assert!(sample_count >= 3);
        let sample_size = |i: usize| -> usize {
            if fixed_size != 0 {
                fixed_size
            } else {
                let at = 12 + i * 4;
                u32::from_be_bytes(stsz[at..at + 4].try_into().unwrap()) as usize
            }
        };
        let chunk0_offset = if let Some(stco) = find_box(stbl, b"stco") {
            u32::from_be_bytes(stco[8..12].try_into().unwrap()) as usize
        } else {
            let co64 = find_box(stbl, b"co64").expect("stco or co64");
            u64::from_be_bytes(co64[8..16].try_into().unwrap()) as usize
        };

        let mut samples = Vec::new();
        let mut off = chunk0_offset;
        for idx in 0..sample_count.min(4) {
            let len = sample_size(idx);
            samples.push(mp4[off..off + len].to_vec());
            off += len;
        }

        let decoder: Arc<dyn MediaDecoder> = Arc::new(DesktopVideo);
        let matrix = decoder.codec_capability_matrix();
        assert!(matrix.h264.available(), "host must expose h264 decoder");
        let queue = VideoDecoderQueue::new(decoder, None);
        let config = VideoDecoderConfig {
            codec: "avc1.42E01E".to_string(),
            coded_width: None,
            coded_height: None,
            description: Some(avcc.to_vec().into()),
            hardware_acceleration: HardwareAcceleration::PreferSoftware,
            optimize_for_latency: true,
        };
        let support = queue.is_config_supported(&config);
        assert!(support.supported);
        assert_eq!(support.codec, Some(MediaCodec::H264));
        assert!(
            !queue
                .is_config_supported(&VideoDecoderConfig::new("mp4a.40.2"))
                .supported
        );

        // probe vp9, av1, and hevc capabilities and verify unsupported codec configure fails cleanly
        // without poisoning the queue before reconfiguring h264
        for (token, expected) in [
            ("vp09.00.10.08", MediaCodec::Vp9),
            ("av01.0.04M.08", MediaCodec::Av1),
            ("hvc1.1.6.L93.B0", MediaCodec::Hevc),
        ] {
            let probed = queue.is_config_supported(&VideoDecoderConfig::new(token));
            assert_eq!(probed.codec, Some(expected));
            assert_eq!(probed.supported, matrix.detail(expected).available());
        }
        assert!(
            queue
                .configure(VideoDecoderConfig::new("bogus-codec"))
                .is_err()
        );
        assert_eq!(queue.state(), DecoderQueueState::Unconfigured);

        queue.configure(config.clone()).expect("configure h264");
        assert_eq!(queue.state(), DecoderQueueState::Configured);
        for (idx, sample) in samples.iter().enumerate() {
            queue
                .decode(EncodedVideoChunk {
                    kind: if idx == 0 {
                        EncodedChunkKind::Key
                    } else {
                        EncodedChunkKind::Delta
                    },
                    timestamp_us: idx as i64 * 33_333,
                    duration_us: Some(33_333),
                    data: sample.clone().into(),
                })
                .expect("decode chunk");
        }
        let flush_token = queue.flush().expect("flush");
        queue
            .wait_flush(flush_token, Duration::from_secs(5))
            .expect("flush real h264 frames");
        let frames = queue.drain_frames();
        assert!(
            !frames.is_empty(),
            "real h264 decode must emit decoded video frames"
        );
        for decoded in &frames {
            assert!(decoded.frame.width > 0 && decoded.frame.height > 0);
            assert_eq!(
                decoded.frame.bgra.len(),
                decoded.frame.width as usize * decoded.frame.height as usize * 4
            );
        }

        // reset and reconfigure cleanly
        queue.reset().expect("reset");
        assert_eq!(queue.state(), DecoderQueueState::Unconfigured);
        queue.configure(config).expect("reconfigure");
        queue.close();
        assert_eq!(queue.state(), DecoderQueueState::Closed);
    }

    #[test]
    fn webcodecs_audio_queue_decodes_real_aac_chunks_from_voiced_mp4() {
        if host_lacks_codecs() {
            return;
        }
        use ceri_engine::{
            AudioDecoderConfig, AudioDecoderQueue, DecoderQueueState, EncodedAudioChunk,
            EncodedChunkKind, MediaCodec,
        };
        use std::sync::Arc;
        use std::time::Duration;

        fn boxes(mut data: &[u8]) -> Vec<(&[u8], &[u8])> {
            let mut out = Vec::new();
            while data.len() >= 8 {
                let raw_size = u32::from_be_bytes(data[..4].try_into().unwrap()) as usize;
                let (size, header) = if raw_size == 1 && data.len() >= 16 {
                    (
                        u64::from_be_bytes(data[8..16].try_into().unwrap()) as usize,
                        16,
                    )
                } else if raw_size == 0 {
                    (data.len(), 8)
                } else {
                    (raw_size, 8)
                };
                if size < header || size > data.len() {
                    break;
                }
                out.push((&data[4..8], &data[header..size]));
                data = &data[size..];
            }
            out
        }

        fn find_box<'a>(data: &'a [u8], tag: &[u8; 4]) -> Option<&'a [u8]> {
            boxes(data)
                .into_iter()
                .find(|(k, _)| *k == tag)
                .map(|(_, b)| b)
        }

        fn read_esds_asc(esds: &[u8]) -> Option<Vec<u8>> {
            // walk iso 14496-1 descriptors inside fullbox esds (tag 0x03 -> 0x04 -> 0x05)
            fn read_len(buf: &[u8], pos: &mut usize) -> Option<usize> {
                let mut len = 0usize;
                for _ in 0..4 {
                    let byte = *buf.get(*pos)?;
                    *pos += 1;
                    len = (len << 7) | usize::from(byte & 0x7f);
                    if byte & 0x80 == 0 {
                        return Some(len);
                    }
                }
                Some(len)
            }
            let mut pos = 4;
            while pos < esds.len() {
                let tag = esds[pos];
                pos += 1;
                let len = read_len(esds, &mut pos)?;
                let end = (pos + len).min(esds.len());
                match tag {
                    0x03 => {
                        let flags = *esds.get(pos + 2)?;
                        pos += 3;
                        if flags & 0x80 != 0 {
                            pos += 2;
                        }
                        if flags & 0x40 != 0 {
                            let url_len = usize::from(*esds.get(pos)?);
                            pos += 1 + url_len;
                        }
                        if flags & 0x20 != 0 {
                            pos += 2;
                        }
                    }
                    0x04 => {
                        pos += 13;
                    }
                    0x05 => {
                        return Some(esds[pos..end].to_vec());
                    }
                    _ => {
                        pos = end;
                    }
                }
            }
            None
        }

        let mp4_path: PathBuf = [
            env!("CARGO_MANIFEST_DIR"),
            "tests",
            "fixtures",
            "voiced.mp4",
        ]
        .iter()
        .collect();
        let mp4 = std::fs::read(mp4_path).expect("read voiced.mp4");
        let moov = find_box(&mp4, b"moov").expect("moov");
        let soun_mdia = boxes(moov)
            .into_iter()
            .filter(|(k, _)| *k == b"trak")
            .find_map(|(_, trak)| {
                let mdia = find_box(trak, b"mdia")?;
                let hdlr = find_box(mdia, b"hdlr")?;
                (hdlr.get(8..12) == Some(b"soun")).then_some(mdia)
            })
            .expect("audio track");
        let stbl = find_box(find_box(soun_mdia, b"minf").expect("minf"), b"stbl").expect("stbl");
        let stsd = find_box(stbl, b"stsd").expect("stsd");
        let mp4a = find_box(&stsd[8..], b"mp4a").expect("mp4a sample entry");
        let channels = u16::from_be_bytes(mp4a[16..18].try_into().unwrap()) as u32;
        let sample_rate = u32::from_be_bytes(mp4a[24..28].try_into().unwrap()) >> 16;
        let esds = find_box(&mp4a[28..], b"esds").expect("esds");
        let asc = read_esds_asc(esds).expect("aac AudioSpecificConfig");

        let stsz = find_box(stbl, b"stsz").expect("stsz");
        let fixed_size = u32::from_be_bytes(stsz[4..8].try_into().unwrap()) as usize;
        let sample_count = u32::from_be_bytes(stsz[8..12].try_into().unwrap()) as usize;
        let sample_size = |i: usize| -> usize {
            if fixed_size != 0 {
                fixed_size
            } else {
                let at = 12 + i * 4;
                u32::from_be_bytes(stsz[at..at + 4].try_into().unwrap()) as usize
            }
        };
        let stco = find_box(stbl, b"stco").expect("stco");
        let chunk_count = u32::from_be_bytes(stco[4..8].try_into().unwrap()) as usize;
        let chunk_offsets: Vec<usize> = (0..chunk_count)
            .map(|i| u32::from_be_bytes(stco[8 + i * 4..12 + i * 4].try_into().unwrap()) as usize)
            .collect();
        let stsc = find_box(stbl, b"stsc").expect("stsc");
        let stsc_count = u32::from_be_bytes(stsc[4..8].try_into().unwrap()) as usize;
        let stsc_entries: Vec<(usize, usize)> = (0..stsc_count)
            .map(|i| {
                let first =
                    u32::from_be_bytes(stsc[8 + i * 12..12 + i * 12].try_into().unwrap()) as usize;
                let per_chunk =
                    u32::from_be_bytes(stsc[12 + i * 12..16 + i * 12].try_into().unwrap()) as usize;
                (first, per_chunk)
            })
            .collect();

        let mut packets = Vec::with_capacity(sample_count);
        let mut sample_idx = 0usize;
        for (chunk_idx, &chunk_off) in chunk_offsets.iter().enumerate() {
            let chunk_num = chunk_idx + 1;
            let per_chunk = stsc_entries
                .iter()
                .rev()
                .find(|&&(first, _)| chunk_num >= first)
                .map(|&(_, count)| count)
                .unwrap_or(1);
            let mut off = chunk_off;
            for _ in 0..per_chunk {
                if sample_idx >= sample_count {
                    break;
                }
                let len = sample_size(sample_idx);
                packets.push(mp4[off..off + len].to_vec());
                off += len;
                sample_idx += 1;
            }
        }
        assert_eq!(packets.len(), sample_count);

        let decoder: Arc<dyn MediaDecoder> = Arc::new(DesktopVideo);
        let queue = AudioDecoderQueue::new(decoder, None);
        let config = AudioDecoderConfig {
            codec: "mp4a.40.2".to_string(),
            sample_rate,
            number_of_channels: channels,
            description: Some(asc.into()),
        };
        let support = queue.is_config_supported(&config);
        assert!(support.supported, "host must expose aac audio decoder");
        assert_eq!(support.codec, Some(MediaCodec::Aac));

        queue.configure(config.clone()).expect("configure aac");
        assert_eq!(queue.state(), DecoderQueueState::Configured);
        let frame_dur_us = (1024u64 * 1_000_000) / u64::from(sample_rate);
        for (idx, packet) in packets.iter().enumerate() {
            queue
                .decode(EncodedAudioChunk {
                    kind: EncodedChunkKind::Key,
                    timestamp_us: (idx as i64) * frame_dur_us as i64,
                    duration_us: Some(frame_dur_us),
                    data: packet.clone().into(),
                })
                .expect("decode aac chunk");
        }
        let token = queue.flush().expect("flush aac");
        queue
            .wait_flush(token, Duration::from_secs(5))
            .expect("flush real aac samples");
        let blocks = queue.drain_data();
        assert!(!blocks.is_empty(), "aac decode must emit audio data");

        let mut timed_samples = Vec::new();
        let mut cursor = 0usize;
        for block in &blocks {
            assert_eq!(block.sample_rate, 48_000);
            assert_eq!(block.number_of_channels, 1);
            assert_eq!(block.samples.len(), block.number_of_frames as usize);
            for &s in &block.samples {
                timed_samples.push((cursor as f64 / 48_000.0, s));
                cursor += 1;
            }
        }
        assert!(
            cursor >= 40_000,
            "expected ~1s of decoded aac audio, got {cursor} samples"
        );
        assert!(
            loudness(&timed_samples, 0.05, 0.42) < 0.03,
            "first half of voiced.mp4 must stay silent"
        );
        let tone = loudness(&timed_samples, 0.58, 0.92);
        assert!(
            (tone - 0.354).abs() < 0.08,
            "expected ~0.354 rms 440 hz tone, got {tone}"
        );

        queue.reset().expect("reset aac");
        assert_eq!(queue.state(), DecoderQueueState::Unconfigured);
        queue.configure(config).expect("reconfigure aac");
        queue.close();
        assert_eq!(queue.state(), DecoderQueueState::Closed);
    }

    #[test]
    fn webcodecs_audio_queue_decodes_real_opus_chunks_from_voiced_webm() {
        if host_lacks_codecs() {
            return;
        }
        use ceri_engine::{
            AudioDecoderConfig, AudioDecoderQueue, DecoderQueueState, EncodedAudioChunk,
            EncodedChunkKind, MediaCodec,
        };
        use std::sync::Arc;
        use std::time::Duration;

        fn read_vint(buf: &[u8], pos: usize, mask: bool) -> Option<(u64, usize)> {
            let first = *buf.get(pos)?;
            if first == 0 {
                return None;
            }
            let width = first.leading_zeros() as usize + 1;
            if width > 8 || pos + width > buf.len() {
                return None;
            }
            let mut val = if mask {
                u64::from(first & ((1u8 << (8 - width)) - 1))
            } else {
                u64::from(first)
            };
            for &b in &buf[pos + 1..pos + width] {
                val = (val << 8) | u64::from(b);
            }
            Some((val, pos + width))
        }

        fn walk_ebml(buf: &[u8], start: usize, end: usize) -> Vec<(u64, usize, usize)> {
            let mut out = Vec::new();
            let mut pos = start;
            while pos < end {
                let Some((eid, next)) = read_vint(buf, pos, false) else {
                    break;
                };
                let Some((sz, payload)) = read_vint(buf, next, true) else {
                    break;
                };
                let elem_end = payload.saturating_add(sz as usize).min(end);
                out.push((eid, payload, elem_end));
                pos = elem_end;
            }
            out
        }

        let webm_path: PathBuf = [
            env!("CARGO_MANIFEST_DIR"),
            "tests",
            "fixtures",
            "voiced.webm",
        ]
        .iter()
        .collect();
        let webm = std::fs::read(webm_path).expect("read voiced.webm");
        let seg = walk_ebml(&webm, 0, webm.len())
            .into_iter()
            .find(|&(eid, _, _)| eid == 0x1853_8067)
            .expect("webm segment");
        let mut audio_track = None;
        let mut opus_head = None;
        let mut packets: Vec<(i64, Vec<u8>)> = Vec::new();
        for (eid, s, e) in walk_ebml(&webm, seg.1, seg.2) {
            if eid == 0x1654_AE6B {
                for (teid, ts, te) in walk_ebml(&webm, s, e) {
                    if teid == 0xAE {
                        let (mut tnum, mut ttype, mut priv_data) = (None, None, None);
                        for (feid, fs, fe) in walk_ebml(&webm, ts, te) {
                            match feid {
                                0xD7 => {
                                    let mut v = 0u64;
                                    for &b in &webm[fs..fe] {
                                        v = (v << 8) | u64::from(b);
                                    }
                                    tnum = Some(v);
                                }
                                0x83 => {
                                    let mut v = 0u64;
                                    for &b in &webm[fs..fe] {
                                        v = (v << 8) | u64::from(b);
                                    }
                                    ttype = Some(v);
                                }
                                0x63A2 => priv_data = Some(webm[fs..fe].to_vec()),
                                _ => {}
                            }
                        }
                        if ttype == Some(2) {
                            audio_track = tnum;
                            opus_head = priv_data;
                        }
                    }
                }
            } else if eid == 0x1F43_B675 {
                let mut cluster_ms = 0i64;
                for (ceid, cs, ce) in walk_ebml(&webm, s, e) {
                    if ceid == 0xE7 {
                        let mut v = 0u64;
                        for &b in &webm[cs..ce] {
                            v = (v << 8) | u64::from(b);
                        }
                        cluster_ms = v as i64;
                    } else if ceid == 0xA3
                        && let Some((tnum, p)) = read_vint(&webm, cs, true)
                        && Some(tnum) == audio_track
                        && p + 3 <= ce
                    {
                        let rel_ms = i16::from_be_bytes([webm[p], webm[p + 1]]) as i64;
                        let ts_us = (cluster_ms + rel_ms) * 1_000;
                        packets.push((ts_us, webm[p + 3..ce].to_vec()));
                    }
                }
            }
        }
        let opus_head = opus_head.expect("OpusHead CodecPrivate");
        assert!(opus_head.starts_with(b"OpusHead"));
        assert!(packets.len() >= 40, "expected ~50 opus packets");

        let decoder: Arc<dyn MediaDecoder> = Arc::new(DesktopVideo);
        let queue = AudioDecoderQueue::new(decoder, None);
        let config = AudioDecoderConfig {
            codec: "opus".to_string(),
            sample_rate: 48_000,
            number_of_channels: 1,
            description: Some(opus_head.into()),
        };
        let support = queue.is_config_supported(&config);
        assert_eq!(support.codec, Some(MediaCodec::Opus));
        if cfg!(not(target_os = "windows")) {
            assert!(
                support.supported,
                "linux ffmpeg host must expose opus decoder"
            );
        }
        if !support.supported {
            assert!(queue.configure(config).is_err());
            return;
        }

        queue.configure(config).expect("configure opus");
        assert_eq!(queue.state(), DecoderQueueState::Configured);
        for (ts_us, packet) in &packets {
            queue
                .decode(EncodedAudioChunk {
                    kind: EncodedChunkKind::Key,
                    timestamp_us: *ts_us,
                    duration_us: Some(20_000),
                    data: packet.clone().into(),
                })
                .expect("decode opus chunk");
        }
        let token = queue.flush().expect("flush opus");
        queue
            .wait_flush(token, Duration::from_secs(5))
            .expect("flush real opus samples");
        let blocks = queue.drain_data();
        assert!(!blocks.is_empty(), "opus decode must emit audio data");

        let mut timed_samples = Vec::new();
        let mut cursor = 0usize;
        for block in &blocks {
            assert_eq!(block.sample_rate, 48_000);
            assert_eq!(block.number_of_channels, 1);
            for &s in &block.samples {
                timed_samples.push((cursor as f64 / 48_000.0, s));
                cursor += 1;
            }
        }
        assert!(
            cursor >= 40_000,
            "expected ~1s of decoded opus audio, got {cursor} samples"
        );
        assert!(
            loudness(&timed_samples, 0.05, 0.42) < 0.03,
            "first half of voiced.webm must stay silent"
        );
        let tone = loudness(&timed_samples, 0.58, 0.92);
        assert!(
            (tone - 0.354).abs() < 0.08,
            "expected ~0.354 rms 440 hz tone, got {tone}"
        );
    }

    #[test]
    fn webcodecs_video_encoder_host_roundtrips_h264_with_forced_keyframe() {
        if host_lacks_codecs() {
            return;
        }
        use ceri_engine::{
            EncodedChunkKind, EncoderQueueState, MediaEncoder, VideoDecoderQueue,
            VideoEncodeOptions, VideoEncoderConfig, VideoEncoderHost, VideoFrame,
        };
        use std::sync::Arc;
        use std::time::Duration;

        let platform = Arc::new(DesktopVideo);
        let matrix = platform.encoder_capability_matrix();
        assert!(
            matrix.h264.available(),
            "platform must expose an h264 encoder: {matrix:?}"
        );

        let encoder = VideoEncoderHost::new(platform.clone(), None);
        let cfg = VideoEncoderConfig::new("avc1.42e01e", 64, 64);
        assert!(encoder.is_config_supported(&cfg).supported);
        assert!(
            !encoder
                .is_config_supported(&VideoEncoderConfig::new("bogus-video", 64, 64))
                .supported
        );

        encoder.configure(cfg).expect("configure h264 encoder");
        assert_eq!(encoder.state(), EncoderQueueState::Configured);

        let solid_bgra = |b: u8, g: u8, r: u8| -> VideoFrame {
            let mut bgra = Vec::with_capacity(64 * 64 * 4);
            for _ in 0..(64 * 64) {
                bgra.extend_from_slice(&[b, g, r, 255]);
            }
            VideoFrame {
                time: 0.0,
                width: 64,
                height: 64,
                bgra,
                surface: None,
            }
        };

        // encode 6 frames: red, red, green, green (forced keyframe), blue, blue
        let colors = [
            (20u8, 20u8, 230u8),
            (20, 20, 230),
            (20, 220, 20),
            (20, 220, 20),
            (230, 30, 20),
            (230, 30, 20),
        ];
        for (idx, &(b, g, r)) in colors.iter().enumerate() {
            if idx == 3 {
                encoder
                    .reconfigure_bitrate(1_200_000)
                    .expect("mid-stream video bitrate reconfigure");
                assert_eq!(encoder.configured_bitrate(), Some(1_200_000));
                assert_eq!(encoder.bitrate_reconfigurations(), 1);
            }
            encoder
                .encode(
                    solid_bgra(b, g, r),
                    idx as i64 * 33_333,
                    Some(33_333),
                    VideoEncodeOptions {
                        key_frame: idx == 0 || idx == 3,
                    },
                )
                .expect("enqueue video encode");
        }
        let ftok = encoder.flush().expect("flush video encoder");
        encoder
            .wait_flush(ftok, Duration::from_secs(10))
            .expect("wait video encoder flush");
        let packets = encoder.drain_packets();
        assert!(
            packets.len() >= 4,
            "expected at least 4 encoded h264 chunks, got {}",
            packets.len()
        );
        assert_eq!(packets[0].chunk.kind, EncodedChunkKind::Key);
        let key_count = packets
            .iter()
            .filter(|p| p.chunk.kind == EncodedChunkKind::Key)
            .count();
        assert!(
            key_count >= 2,
            "forced keyframe must emit >= 2 IDR chunks, got {key_count}"
        );
        let decoder_cfg = packets[0]
            .decoder_config
            .clone()
            .expect("first packet carries decoder config");

        // round-trip encoded h264 packets back through VideoDecoderQueue
        let decoder = VideoDecoderQueue::new(platform, None);
        decoder
            .configure(decoder_cfg)
            .expect("configure h264 decoder");
        for packet in &packets {
            decoder
                .decode(packet.chunk.clone())
                .expect("decode encoded h264 chunk");
        }
        let dtok = decoder.flush().expect("flush h264 decoder");
        decoder
            .wait_flush(dtok, Duration::from_secs(10))
            .expect("wait h264 decoder flush");
        let decoded = decoder.drain_frames();
        assert!(
            decoded.len() >= 4,
            "expected >= 4 decoded round-trip frames, got {}",
            decoded.len()
        );
        let avg_bgr = |frame: &VideoFrame| -> (f64, f64, f64) {
            let mut sum = (0.0f64, 0.0f64, 0.0f64);
            let n = (frame.bgra.len() / 4).max(1) as f64;
            for px in frame.bgra.as_chunks::<4>().0 {
                sum.0 += f64::from(px[0]);
                sum.1 += f64::from(px[1]);
                sum.2 += f64::from(px[2]);
            }
            (sum.0 / n, sum.1 / n, sum.2 / n)
        };
        assert_eq!((decoded[0].frame.width, decoded[0].frame.height), (64, 64));
        let first_bgr = avg_bgr(&decoded[0].frame);
        let last_bgr = avg_bgr(&decoded.last().expect("last frame").frame);
        assert!(
            first_bgr.2 > first_bgr.0 + 100.0 && first_bgr.2 > first_bgr.1 + 100.0,
            "first decoded frame should be predominantly red, got bgr={first_bgr:?}"
        );
        assert!(
            last_bgr.0 > last_bgr.2 + 100.0 && last_bgr.0 > last_bgr.1 + 100.0,
            "last decoded frame should be predominantly blue, got bgr={last_bgr:?}"
        );

        // verify reset and close transitions
        encoder.reset().expect("reset video encoder");
        assert_eq!(encoder.state(), EncoderQueueState::Unconfigured);
        encoder.close();
        assert_eq!(encoder.state(), EncoderQueueState::Closed);
    }

    #[test]
    fn webcodecs_audio_encoder_host_roundtrips_aac_and_opus_when_available() {
        if host_lacks_codecs() {
            return;
        }
        use ceri_engine::{
            AudioDecoderQueue, AudioEncoderConfig, AudioEncoderHost, DecodedAudioData,
            EncoderQueueState, MediaEncoder,
        };
        use std::sync::Arc;
        use std::time::Duration;

        let platform = Arc::new(DesktopVideo);
        let matrix = platform.encoder_capability_matrix();
        assert!(
            matrix.aac.available(),
            "platform must expose an aac encoder: {matrix:?}"
        );

        let verify_roundtrip = |codec_str: &str| {
            let sample_rate = 48_000u32;
            let channels = 2u32;
            let encoder = AudioEncoderHost::new(platform.clone(), None);
            let cfg = AudioEncoderConfig::new(codec_str, sample_rate, channels);
            assert!(encoder.is_config_supported(&cfg).supported);
            encoder.configure(cfg).expect("configure audio encoder");

            // synthesize 0.5 seconds of 440 hz stereo sine wave across 10 chunks
            let chunk_frames = 2_400usize;
            for block in 0..10usize {
                if block == 5 {
                    encoder
                        .reconfigure_bitrate(192_000)
                        .expect("mid-stream audio bitrate reconfigure");
                    assert_eq!(encoder.configured_bitrate(), Some(192_000));
                    assert_eq!(encoder.bitrate_reconfigurations(), 1);
                }
                let mut pcm = Vec::with_capacity(chunk_frames * channels as usize);
                let base = block * chunk_frames;
                for i in 0..chunk_frames {
                    let t = (base + i) as f64 / f64::from(sample_rate);
                    let sample = (2.0 * std::f64::consts::PI * 440.0 * t).sin() as f32 * 0.5;
                    pcm.push(sample);
                    pcm.push(sample);
                }
                let ts_us = (base as i64 * 1_000_000) / i64::from(sample_rate);
                let data = DecodedAudioData::from_interleaved(ts_us, sample_rate, channels, pcm);
                encoder.encode(data).expect("enqueue audio encode");
            }
            let ftok = encoder.flush().expect("flush audio encoder");
            encoder
                .wait_flush(ftok, Duration::from_secs(10))
                .expect("wait audio encoder flush");
            let packets = encoder.drain_packets();
            assert!(
                packets.len() >= 10,
                "{codec_str}: expected >= 10 encoded audio packets, got {}",
                packets.len()
            );
            let decoder_cfg = packets[0]
                .decoder_config
                .clone()
                .expect("first audio packet carries decoder config");

            let decoder = AudioDecoderQueue::new(platform.clone(), None);
            decoder
                .configure(decoder_cfg)
                .expect("configure audio decoder");
            for packet in &packets {
                decoder
                    .decode(packet.chunk.clone())
                    .expect("decode encoded audio chunk");
            }
            let dtok = decoder.flush().expect("flush audio decoder");
            decoder
                .wait_flush(dtok, Duration::from_secs(10))
                .expect("wait audio decoder flush");
            let decoded = decoder.drain_data();
            assert!(!decoded.is_empty(), "{codec_str}: decoded audio empty");

            let mut left = Vec::new();
            for block in &decoded {
                assert_eq!(block.sample_rate, sample_rate);
                assert_eq!(block.number_of_channels, channels);
                let mut ch0 = vec![0.0f32; block.number_of_frames as usize];
                block.copy_to_channel(0, &mut ch0).expect("copy ch0");
                left.extend_from_slice(&ch0);
            }
            assert!(
                left.len() >= 16_000,
                "{codec_str}: expected >= 16k decoded samples, got {}",
                left.len()
            );
            // skip encoder/decoder priming window and measure rms + 440 hz energy vs 1000 hz
            let mid = &left[4_000..14_000];
            let rms = (mid
                .iter()
                .map(|&s| f64::from(s) * f64::from(s))
                .sum::<f64>()
                / mid.len() as f64)
                .sqrt();
            assert!(
                (rms - 0.354).abs() < 0.12,
                "{codec_str}: expected ~0.354 rms sine wave, got {rms}"
            );
            let goertzel = |freq_hz: f64| -> f64 {
                let w = 2.0 * std::f64::consts::PI * freq_hz / f64::from(sample_rate);
                let coeff = 2.0 * w.cos();
                let (mut s1, mut s2) = (0.0f64, 0.0f64);
                for &x in mid {
                    let s0 = f64::from(x) + coeff * s1 - s2;
                    s2 = s1;
                    s1 = s0;
                }
                (s1 * s1 + s2 * s2 - coeff * s1 * s2).max(0.0).sqrt() / mid.len() as f64
            };
            let mag_440 = goertzel(440.0);
            let mag_1000 = goertzel(1000.0);
            assert!(
                mag_440 > 0.15 && mag_440 > mag_1000 * 10.0,
                "{codec_str}: 440 hz energy ({mag_440}) must dominate 1000 hz ({mag_1000})"
            );

            encoder.reset().expect("reset audio encoder");
            assert_eq!(encoder.state(), EncoderQueueState::Unconfigured);
            encoder.close();
            assert_eq!(encoder.state(), EncoderQueueState::Closed);
        };

        verify_roundtrip("mp4a.40.2");
        if matrix.opus.available() {
            verify_roundtrip("opus");
        }
    }

    #[test]
    fn keyframe_and_timestamp_seek_recovery_across_eof_and_edge_targets() {
        if host_lacks_codecs() {
            return;
        }
        let reel = std::path::PathBuf::from(env!("CARGO_MANIFEST_DIR"))
            .join("tests")
            .join("fixtures")
            .join("reel.mp4");
        let mut reader = DesktopVideo
            .open(&MediaSource::File(reel))
            .expect("open reel.mp4");
        let info = reader.info();
        assert!(info.width > 0 && info.height > 0);
        let first = reader
            .read()
            .expect("first frame")
            .expect("stream has frame 0");
        assert!(first.time.is_finite() && first.time >= 0.0);

        // drain past eof then seek back to keyframe 0 and verify clean recovery
        let mut count = 1usize;
        while reader.read().expect("drain read").is_some() {
            count += 1;
            if count > 512 {
                break;
            }
        }
        reader.seek(0.0).expect("seek to start after eof");
        let recovered = reader
            .read()
            .expect("post-eof read")
            .expect("frame after eof recovery");
        assert!(
            recovered.time <= first.time + 0.05,
            "expected keyframe near start, got {}",
            recovered.time
        );

        // non-finite and negative targets clamp cleanly to start
        reader.seek(f64::NAN).expect("nan seek clamps cleanly");
        let after_nan = reader
            .read()
            .expect("post-nan read")
            .expect("frame after nan seek");
        assert!(after_nan.time >= 0.0 && after_nan.time <= 0.1);

        reader.seek(-5.0).expect("negative seek clamps cleanly");
        let after_neg = reader
            .read()
            .expect("post-neg read")
            .expect("frame after neg seek");
        assert!(after_neg.time >= 0.0 && after_neg.time <= 0.1);

        // mid-stream seek lands at or before target and advances monotonically
        if info.duration.is_finite() && info.duration > 0.4 {
            let mid = info.duration * 0.5;
            reader.seek(mid).expect("mid-stream seek");
            let mut prev_t = -1.0;
            let mut saw_frame = false;
            for _ in 0..8 {
                let Some(frame) = reader.read().expect("post-mid read") else {
                    break;
                };
                assert!(
                    frame.time >= prev_t - 0.002,
                    "timestamps regressed: {} < {}",
                    frame.time,
                    prev_t
                );
                prev_t = frame.time;
                saw_frame = true;
            }
            assert!(saw_frame, "mid-stream seek produced no frames");

            // seeking past duration must recover cleanly without error
            reader.seek(info.duration + 10.0).expect("past-eof seek");
            reader.seek(0.0).expect("rewind after past-eof seek");
            assert!(
                reader.read().expect("rewind read").is_some(),
                "reader stayed stuck after past-eof seek"
            );
        }
    }

    #[cfg(target_os = "windows")]
    #[test]
    fn software_nv12_unpack_matches_gpu_chroma_siting_on_edges() {
        use super::platform::{Area, CpuUnpack, unpack_nv12, unpacking_rows};
        use windows::Win32::Graphics::Dxgi::Common::DXGI_COLOR_SPACE_YCBCR_STUDIO_G22_LEFT_P709;

        let coded = (8u32, 8u32);
        let pitch = 16usize;
        let picture = Area {
            left: 2,
            top: 2,
            width: 6,
            height: 4,
        };
        let rows = unpacking_rows(DXGI_COLOR_SPACE_YCBCR_STUDIO_G22_LEFT_P709, picture, coded)
            .expect("bt.709 studio rows");
        let mut y_plane = vec![0u8; pitch * coded.1 as usize];
        let mut uv_plane = vec![128u8; pitch * (coded.1 as usize / 2)];
        for sy in 0..coded.1 as usize {
            for sx in 0..coded.0 as usize {
                y_plane[sy * pitch + sx] = (20 + sx * 24 + sy * 12) as u8;
            }
        }
        // sharp red/blue chroma boundary between chroma columns 1 and 2 and rows 1 and 2
        for cy in 0..(coded.1 / 2) as usize {
            for cx in 0..(coded.0 / 2) as usize {
                let (u, v) = if cx < 2 && cy < 2 {
                    (90u8, 235u8)
                } else {
                    (230u8, 105u8)
                };
                uv_plane[cy * pitch + cx * 2] = u;
                uv_plane[cy * pitch + cx * 2 + 1] = v;
            }
        }
        let bgra = unpack_nv12(
            &y_plane,
            &uv_plane,
            pitch,
            coded,
            picture,
            CpuUnpack::from_rows(rows),
        )
        .expect("nv12 unpack");
        assert_eq!(bgra.len(), (picture.width * picture.height * 4) as usize);
        let (cw, ch) = ((coded.0 / 2) as f32, (coded.1 / 2) as f32);
        for row in 0..picture.height as usize {
            for col in 0..picture.width as usize {
                let (sx, sy) = (picture.left as usize + col, picture.top as usize + row);
                let y = f32::from(y_plane[sy * pitch + sx]) / 255.0;
                // exact d3d11 linear sample of chroma at (sx + 0.5) / coded.0
                let tx = ((sx as f32 + 0.5) / coded.0 as f32 * cw - 0.5).clamp(0.0, cw - 1.0);
                let ty = ((sy as f32 + 0.5) / coded.1 as f32 * ch - 0.5).clamp(0.0, ch - 1.0);
                let (x0, y0) = (tx.floor() as usize, ty.floor() as usize);
                let (x1, y1) = ((x0 + 1).min(cw as usize - 1), (y0 + 1).min(ch as usize - 1));
                let (fx, fy) = (tx - x0 as f32, ty - y0 as f32);
                let sample = |offset: usize| {
                    let c00 = f32::from(uv_plane[y0 * pitch + x0 * 2 + offset]) / 255.0;
                    let c10 = f32::from(uv_plane[y0 * pitch + x1 * 2 + offset]) / 255.0;
                    let c01 = f32::from(uv_plane[y1 * pitch + x0 * 2 + offset]) / 255.0;
                    let c11 = f32::from(uv_plane[y1 * pitch + x1 * 2 + offset]) / 255.0;
                    (c00 * (1.0 - fx) + c10 * fx) * (1.0 - fy) + (c01 * (1.0 - fx) + c11 * fx) * fy
                };
                let (u, v) = (sample(0), sample(1));
                let chan = |r: [f32; 4]| {
                    ((r[0] * y + r[1] * u + r[2] * v + r[3]).clamp(0.0, 1.0) * 255.0).round() as u8
                };
                let at = (row * picture.width as usize + col) * 4;
                assert!(bgra[at + 2].abs_diff(chan(rows[0])) <= 1);
                assert!(bgra[at + 1].abs_diff(chan(rows[1])) <= 1);
                assert!(bgra[at].abs_diff(chan(rows[2])) <= 1);
                assert_eq!(bgra[at + 3], 255);
            }
        }
    }

    #[cfg(target_os = "windows")]
    #[test]
    fn software_reader_uses_direct_nv12_and_short_forward_seek_keeps_pending() {
        use super::platform::{Reader, gpu};
        use ceri_engine::VideoReader;

        let source = MediaSource::File(reel());
        let software = Reader::open_on(&source, None).expect("software open");
        assert!(
            software.uses_cpu_nv12(),
            "h.264 should decode directly to nv12"
        );

        let Some(gpu) = gpu() else {
            return;
        };
        let mut hardware = Reader::open_on(&source, Some(gpu)).expect("gpu open");
        assert!(
            hardware.has_pending(),
            "gpu open probes frame 0 into pending"
        );
        hardware.seek(0.15).expect("short forward seek");
        assert!(
            hardware.has_pending(),
            "short forward seek should keep pending frame 0 without flushing"
        );
        let first = hardware
            .read()
            .expect("read frame 0")
            .expect("frame 0 present");
        assert!(first.time.abs() < 0.01, "{}", first.time);
        let second = hardware
            .read()
            .expect("read frame 1")
            .expect("frame 1 present");
        assert!((second.time - 0.1).abs() < 0.01, "{}", second.time);
    }

    #[cfg(target_os = "windows")]
    #[test]
    fn mf_dxgi_nv12_surface_presents_through_presenter_nv12_converter_and_cpu_fallback() {
        use super::platform::{Reader, gpu};
        use ceri_engine::{HeadlessD3d11Presenter, Nv12ConvertBackend, VideoReader};

        let Some(gpu) = gpu() else {
            return;
        };
        let source = MediaSource::File(reel());
        let mut hardware = Reader::open_on(&source, Some(gpu)).expect("gpu open");
        let info = hardware.info();
        let frame = hardware
            .read()
            .expect("read frame 0")
            .expect("frame 0 present");
        let surface = frame
            .surface
            .expect("mf hardware reader must emit a shared dxgi surface");

        let mut software = Reader::open_on(&source, None).expect("software open");
        let sw_frame = software
            .read()
            .expect("read software frame 0")
            .expect("software frame 0 present");
        assert_eq!(sw_frame.bgra.len(), (info.width * info.height * 4) as usize);

        let mut presenter = HeadlessD3d11Presenter::new_hardware_or_warp(info.width, info.height)
            .expect("headless d3d11 presenter");

        let backend = presenter
            .present_video_surface(&surface, (info.width, info.height))
            .expect("present mf video surface");
        let gpu_bgra = presenter
            .readback_frame_bgra()
            .expect("readback presented video surface");
        assert_eq!(gpu_bgra.len(), sw_frame.bgra.len());
        assert!(
            surface.nv12_info().is_some(),
            "8-bit sdr mf dxgi reader should expose direct nv12 surface metadata"
        );
        assert_eq!(
            backend,
            Nv12ConvertBackend::GpuNv12,
            "presenter should convert shared mf dxgi nv12 surface on gpu"
        );
        // second present of the same shared surface must reuse cached rtv and plane srvs
        let backend_cached = presenter
            .present_video_surface(&surface, (info.width, info.height))
            .expect("present cached mf video surface");
        assert_eq!(backend_cached, Nv12ConvertBackend::GpuNv12);
        let (rtv_hits, srv_hits) = presenter.nv12_cache_hits();
        assert!(
            rtv_hits >= 1 && srv_hits >= 1,
            "rtv={rtv_hits} srv={srv_hits}"
        );

        // scaled direct gpu present of the shared mf nv12 surface
        let scaled = (info.width * 2, info.height * 2);
        let scaled_backend = presenter
            .present_video_surface(&surface, scaled)
            .expect("present scaled mf video surface");
        assert_eq!(scaled_backend, Nv12ConvertBackend::GpuNv12);
        assert_eq!(
            presenter
                .readback_frame_bgra()
                .expect("scaled readback")
                .len(),
            (scaled.0 * scaled.1 * 4) as usize
        );

        // forced cpu fallback unpacks the same surface and matches within tight tolerance
        presenter.set_nv12_cpu_fallback(true);
        let fallback_backend = presenter
            .present_video_surface(&surface, (info.width, info.height))
            .expect("present mf video surface via cpu fallback");
        assert_eq!(fallback_backend, Nv12ConvertBackend::CpuFallback);
        let fallback_bgra = presenter
            .readback_frame_bgra()
            .expect("readback cpu fallback video surface");
        assert_eq!(fallback_bgra.len(), gpu_bgra.len());

        let max_gpu_vs_fb = gpu_bgra
            .iter()
            .zip(&fallback_bgra)
            .map(|(a, b)| a.abs_diff(*b))
            .max()
            .unwrap_or(u8::MAX);
        assert!(
            max_gpu_vs_fb <= 2,
            "gpu nv12 shader vs cpu fallback differed by {max_gpu_vs_fb} (> 2 LSB)"
        );
        let max_fb_vs_sw = fallback_bgra
            .iter()
            .zip(&sw_frame.bgra)
            .map(|(a, b)| a.abs_diff(*b))
            .max()
            .unwrap_or(u8::MAX);
        assert!(
            max_fb_vs_sw <= 4,
            "mf dxgi nv12 readback vs software decode differed by {max_fb_vs_sw} (> 4 LSB)"
        );
    }

    #[cfg(target_os = "windows")]
    #[test]
    fn mf_dxgi_nv12_zero_readback_overlay_composite_and_fallbacks() {
        use super::platform::{Reader, gpu};
        use ceri_engine::{
            HeadlessD3d11Presenter, Nv12ConvertBackend, Nv12SurfaceInfo, VideoOverlayBlend,
            VideoOverlayFallback, VideoOverlayRect, VideoReader, VideoSurface,
        };
        use std::sync::Arc;
        use std::sync::atomic::{AtomicUsize, Ordering};

        struct CountingSurface {
            inner: Arc<dyn VideoSurface>,
            reads: Arc<AtomicUsize>,
        }

        impl VideoSurface for CountingSurface {
            fn shared_handle(&self) -> isize {
                self.inner.shared_handle()
            }

            fn read(&self) -> Result<Vec<u8>, String> {
                self.reads.fetch_add(1, Ordering::SeqCst);
                self.inner.read()
            }

            fn hdr10(&self) -> bool {
                self.inner.hdr10()
            }

            fn nv12_info(&self) -> Option<Nv12SurfaceInfo> {
                self.inner.nv12_info()
            }

            fn show_hdr(&self, display: bool) {
                self.inner.show_hdr(display);
            }
        }

        let Some(gpu) = gpu() else {
            return;
        };
        let source = MediaSource::File(reel());
        let mut hardware = Reader::open_on(&source, Some(gpu)).expect("gpu open");
        let info = hardware.info();
        let frame = hardware
            .read()
            .expect("read frame 0")
            .expect("frame 0 present");
        let raw_surface = frame
            .surface
            .expect("mf hardware reader must emit a shared dxgi surface");
        let reads = Arc::new(AtomicUsize::new(0));
        let surface: Arc<dyn VideoSurface> = Arc::new(CountingSurface {
            inner: raw_surface,
            reads: reads.clone(),
        });

        let canvas_size = (info.width + 40, info.height + 40);
        let bg_rgba = [24u8, 48, 160, 255];
        let bg_bgra = [160u8, 48, 24, 255];
        let canvas = bg_rgba.repeat((canvas_size.0 * canvas_size.1) as usize);
        let overlay = VideoOverlayRect::new([
            20.0,
            20.0,
            (info.width + 20) as f32,
            (info.height + 20) as f32,
        ])
        .with_radii([12.0; 4])
        .with_opacity(0.85)
        .with_blend(VideoOverlayBlend::SourceOver);

        let mut presenter =
            HeadlessD3d11Presenter::new_hardware_or_warp(canvas_size.0, canvas_size.1)
                .expect("headless d3d11 presenter");
        presenter
            .present_damage(&canvas, canvas_size, canvas_size, Some(1), None, None)
            .expect("canvas background");
        let gpu_res = presenter
            .composite_video_surface_overlay(&surface, overlay)
            .expect("gpu overlay composite");
        assert_eq!(gpu_res.backend, Nv12ConvertBackend::GpuNv12);
        assert!(gpu_res.zero_readback);
        assert_eq!(gpu_res.fallback, None);
        assert_eq!(
            reads.load(Ordering::SeqCst),
            0,
            "hardware d3d11 overlay composite must not read pixels back to cpu"
        );
        let gpu_bgra = presenter.readback_frame_bgra().expect("gpu overlay rb");
        assert_eq!(&gpu_bgra[0..4], &bg_bgra);
        // top-left pixel of the rounded destination rect stays untouched canvas background
        let corner_at = (20 * canvas_size.0 as usize + 20) * 4;
        assert_eq!(&gpu_bgra[corner_at..corner_at + 4], &bg_bgra);

        // verify automatic cpu fallback on screenshot capture, css filter, and occlusion
        for (mut flagged, reason, expected_reads) in [
            (overlay, VideoOverlayFallback::ScreenshotCapture, 1usize),
            (overlay, VideoOverlayFallback::CssFilter, 2usize),
            (overlay, VideoOverlayFallback::Occluded, 3usize),
        ] {
            match reason {
                VideoOverlayFallback::ScreenshotCapture => flagged.screenshot_capture = true,
                VideoOverlayFallback::CssFilter => flagged.has_filter = true,
                VideoOverlayFallback::Occluded => flagged.occluded = true,
                _ => {}
            }
            presenter
                .present_damage(&canvas, canvas_size, canvas_size, Some(2), None, None)
                .expect("reset canvas");
            let fb_res = presenter
                .composite_video_surface_overlay(&surface, flagged)
                .expect("fallback overlay composite");
            assert_eq!(fb_res.backend, Nv12ConvertBackend::CpuFallback);
            assert!(!fb_res.zero_readback);
            assert_eq!(fb_res.fallback, Some(reason));
            assert_eq!(reads.load(Ordering::SeqCst), expected_reads);
            let fb_bgra = presenter.readback_frame_bgra().expect("fallback rb");
            let max_diff = gpu_bgra
                .iter()
                .zip(&fb_bgra)
                .map(|(a, b)| a.abs_diff(*b))
                .max()
                .unwrap_or(u8::MAX);
            assert!(
                max_diff <= 2,
                "mf hardware overlay gpu vs {reason:?} fallback differed by {max_diff} (> 2 LSB)"
            );
        }
    }

    #[test]
    fn non_fragmented_mp4_headers_stop_at_moov() {
        let mut bytes = Vec::new();
        let push_box = |out: &mut Vec<u8>, kind: &[u8; 4], body: &[u8]| {
            out.extend_from_slice(&((8 + body.len()) as u32).to_be_bytes());
            out.extend_from_slice(kind);
            out.extend_from_slice(body);
        };
        push_box(&mut bytes, b"ftyp", b"isom\0\0\0\0");
        push_box(&mut bytes, b"moov", b"\0\0\0\x08mvhd");
        push_box(&mut bytes, b"mdat", &[0u8; 64]);
        push_box(&mut bytes, b"moof", &[0u8; 16]);
        let found = super::mp4::headers(&MediaSource::Bytes {
            body: bytes.into(),
            mime_type: "video/mp4".to_string(),
        });
        assert_eq!(found.len(), 1);
        assert_eq!(&found[0].0, b"moov");
    }

    #[test]
    fn shared_nv12_unpack_produces_expected_bt709_bgra() {
        use super::nv12::{Area, CpuUnpack, unpack_nv12, ycbcr_rows};

        let picture = Area {
            left: 0,
            top: 0,
            width: 4,
            height: 4,
        };
        let rows = ycbcr_rows(0.2126, 0.0722, true, picture, (4, 4));
        // studio black (Y=16, U=128, V=128) on top half, studio white (Y=235, U=128, V=128) on bottom
        let y_plane = [
            16, 16, 16, 16, 16, 16, 16, 16, 235, 235, 235, 235, 235, 235, 235, 235,
        ];
        let uv_plane = [128u8; 8];
        let bgra = unpack_nv12(
            &y_plane,
            &uv_plane,
            4,
            (4, 4),
            picture,
            CpuUnpack::from_rows(rows),
        )
        .expect("nv12 unpack");
        assert_eq!(bgra.len(), 4 * 4 * 4);
        assert_eq!(&bgra[0..4], &[0, 0, 0, 255]);
        assert_eq!(&bgra[8 * 4..8 * 4 + 4], &[255, 255, 255, 255]);
    }

    #[cfg(all(target_os = "linux", target_pointer_width = "64"))]
    #[test]
    fn ffmpeg_abi_struct_offsets_match_libav_7_1() {
        use super::platform::ffmpeg::{
            AvChannelLayout, AvCodecParametersHead, AvContentLightMetadata, AvFormatContext,
            AvFrame, AvFrameSideData, AvIoContext, AvMasteringDisplayMetadata, AvPacket, AvStream,
        };
        use std::mem::offset_of;

        assert_eq!(offset_of!(AvFrameSideData, data), 0x08);
        assert_eq!(offset_of!(AvFrameSideData, size), 0x10);
        assert_eq!(size_of::<AvContentLightMetadata>(), 8);
        assert_eq!(size_of::<AvMasteringDisplayMetadata>(), 88);

        assert_eq!(offset_of!(AvCodecParametersHead, codec_id), 0x04);
        assert_eq!(offset_of!(AvIoContext, buffer), 0x08);
        assert_eq!(offset_of!(AvFormatContext, pb), 0x20);
        assert_eq!(offset_of!(AvFormatContext, nb_streams), 0x2c);
        assert_eq!(offset_of!(AvFormatContext, streams), 0x30);
        assert_eq!(offset_of!(AvFormatContext, start_time), 0x60);
        assert_eq!(offset_of!(AvFormatContext, duration), 0x68);

        assert_eq!(offset_of!(AvStream, codecpar), 0x10);
        assert_eq!(offset_of!(AvStream, time_base), 0x20);
        assert_eq!(offset_of!(AvStream, start_time), 0x28);
        assert_eq!(offset_of!(AvStream, duration), 0x30);
        assert_eq!(offset_of!(AvStream, metadata), 0x50);

        assert_eq!(offset_of!(AvPacket, pts), 0x08);
        assert_eq!(offset_of!(AvPacket, dts), 0x10);
        assert_eq!(offset_of!(AvPacket, stream_index), 0x24);
        assert_eq!(offset_of!(AvPacket, duration), 0x40);

        assert_eq!(offset_of!(AvFrame, linesize), 0x40);
        assert_eq!(offset_of!(AvFrame, extended_data), 0x60);
        assert_eq!(offset_of!(AvFrame, width), 0x68);
        assert_eq!(offset_of!(AvFrame, height), 0x6c);
        assert_eq!(offset_of!(AvFrame, nb_samples), 0x70);
        assert_eq!(offset_of!(AvFrame, format), 0x74);
        assert_eq!(offset_of!(AvFrame, pts), 0x88);
        assert_eq!(offset_of!(AvFrame, pkt_dts), 0x90);
        assert_eq!(offset_of!(AvFrame, sample_rate), 0xc0);
        assert_eq!(offset_of!(AvFrame, flags), 0x124);
        assert_eq!(offset_of!(AvFrame, color_range), 0x128);
        assert_eq!(offset_of!(AvFrame, color_primaries), 0x12c);
        assert_eq!(offset_of!(AvFrame, color_trc), 0x130);
        assert_eq!(offset_of!(AvFrame, colorspace), 0x134);
        assert_eq!(offset_of!(AvFrame, best_effort_timestamp), 0x140);
        assert_eq!(offset_of!(AvFrame, ch_layout), 0x198);
        assert_eq!(offset_of!(AvChannelLayout, nb_channels), 0x04);
    }

    #[cfg(all(target_os = "linux", target_pointer_width = "64"))]
    #[test]
    fn linux_ffmpeg_decodes_mp4_video_audio_seeks_and_edge_fixtures() {
        use super::platform::ffmpeg;
        use ceri_engine::{AudioReader, VideoReader};

        if !ffmpeg::available() {
            return;
        }
        let path = |name: &str| -> PathBuf {
            [env!("CARGO_MANIFEST_DIR"), "tests", "fixtures", name]
                .iter()
                .collect()
        };

        // mp4 h.264 file decode: dimensions, duration, timestamps, luma ramp
        let mut video = ffmpeg::Video::open(&MediaSource::File(path("reel.mp4")))
            .expect("reel.mp4 should open via ffmpeg");
        let info = video.info();
        assert_eq!((info.width, info.height), (64, 32));
        assert!((info.duration - 1.0).abs() < 0.05, "{}", info.duration);
        let mut frames = Vec::new();
        while let Some(frame) = video.read().expect("reel.mp4 frame") {
            assert_eq!((frame.width, frame.height), (64, 32));
            assert_eq!(frame.bgra.len(), 64 * 32 * 4);
            assert_eq!(frame.bgra[3], 255);
            frames.push((frame.time, frame.bgra[(16 * 64 + 32) * 4 + 2]));
        }
        assert_eq!(frames.len(), 10, "{frames:?}");
        for (index, (time, level)) in frames.iter().enumerate() {
            assert!((time - index as f64 / 10.0).abs() < 0.01, "{frames:?}");
            let expected = index as f64 * 11.6;
            assert!((f64::from(*level) - expected).abs() < 8.0, "{frames:?}");
        }

        // backward seek back to 0.0 and forward seek to 0.7 on in-memory custom AVIO bytes
        let body = std::fs::read(path("reel.mp4")).expect("read reel.mp4");
        let mut mem_video = ffmpeg::Video::open(&MediaSource::Bytes {
            body: body.into(),
            mime_type: "video/mp4".to_string(),
        })
        .expect("reel.mp4 should open from memory via custom AVIO");
        mem_video.seek(0.7).expect("seek forward to 0.7");
        let mut sought = Vec::new();
        while let Some(frame) = mem_video.read().expect("frame after seek") {
            sought.push(frame.time);
        }
        assert!(
            sought[0] <= 0.71
                && sought.iter().any(|t| (t - 0.7).abs() < 0.01)
                && sought.iter().any(|t| (t - 0.9).abs() < 0.01),
            "{sought:?}"
        );
        mem_video.seek(0.0).expect("seek back to 0.0");
        let rewound = mem_video
            .read()
            .expect("read after rewind")
            .expect("frame 0 after rewind");
        assert!(rewound.time.abs() < 0.01, "{}", rewound.time);

        // edit-list mp4 starts at t = 0
        let mut edited = ffmpeg::Video::open(&MediaSource::File(path("edited.mp4")))
            .expect("edited.mp4 should open");
        let first = edited
            .read()
            .expect("edited frame 0")
            .expect("frame 0 present");
        assert!(first.time.abs() < 0.005, "{}", first.time);

        // fragmented mp4 duration and full frame decode
        let mut fragmented = ffmpeg::Video::open(&MediaSource::File(path("fragmented.mp4")))
            .expect("fragmented.mp4 should open");
        assert!((fragmented.info().duration - 1.0).abs() < 0.05);
        let mut frag_count = 0usize;
        while fragmented.read().expect("fragmented frame").is_some() {
            frag_count += 1;
        }
        assert_eq!(frag_count, 10);

        // 10-bit hevc pq.mp4 decodes to 256x144 BGRA frames via swscale
        let mut pq =
            ffmpeg::Video::open(&MediaSource::File(path("pq.mp4"))).expect("pq.mp4 should open");
        assert_eq!((pq.info().width, pq.info().height), (256, 144));
        let pq_frame = pq.read().expect("pq frame").expect("pq frame 0");
        assert_eq!(pq_frame.bgra.len(), 256 * 144 * 4);

        // mp4 aac audio decode, tone onset, loudness, and seek
        let mut sound = ffmpeg::Audio::open(&MediaSource::File(path("voiced.mp4")))
            .expect("voiced.mp4 audio should open via ffmpeg")
            .expect("voiced.mp4 has an audio stream");
        let ainfo = sound.info();
        assert_eq!((ainfo.rate, ainfo.channels), (48_000, 1));
        assert!((ainfo.duration - 1.0).abs() < 0.05, "{}", ainfo.duration);
        let whole = timed(&mut sound);
        let onset = whole
            .iter()
            .find(|(_, sample)| sample.abs() > 0.25)
            .map_or(f64::NAN, |&(time, _)| time);
        assert!((onset - 0.5002).abs() < 0.004, "{onset}");
        assert!(loudness(&whole, 0.0, 0.45) < 0.02);
        let tone = loudness(&whole, 0.55, 0.95);
        assert!((tone - 0.354).abs() < 0.06, "{tone}");
        sound.seek(0.7).expect("audio seek");
        let after = timed(&mut sound);
        let start = after.first().map_or(f64::NAN, |&(time, _)| time);
        assert!((0.45..=0.71).contains(&start), "{start}");
        assert!((loudness(&after, 0.72, 0.9) - 0.354).abs() < 0.06);

        // corrupt memory input and video-only audio probe fail cleanly without leaking
        assert!(
            ffmpeg::Video::open(&MediaSource::Bytes {
                body: b"not a valid media container".to_vec().into(),
                mime_type: "video/mp4".to_string(),
            })
            .is_err()
        );
        assert!(
            ffmpeg::Audio::open(&MediaSource::File(path("reel.mp4")))
                .unwrap()
                .is_none()
        );
        let silent = MediaSource::Bytes {
            body: ceri_engine::MediaBytes::Static(include_bytes!("../tests/fixtures/reel.webm")),
            mime_type: "video/webm".to_string(),
        };
        assert!(ffmpeg::Audio::open(&silent).unwrap().is_none());
        assert_eq!(
            DesktopVideo.open_audio(&silent).err().as_deref(),
            Some("the media has no audio stream")
        );

        // end-to-end html <video> element playback and seek via DesktopVideo + DesktopAudio
        let mut resources = ceri_engine::ResourceBundle::default();
        resources
            .insert(
                "/voiced.mp4",
                "video/mp4",
                std::fs::read(path("voiced.mp4")).expect("read voiced.mp4"),
            )
            .expect("insert mp4");
        resources
            .insert(
                "/index.html",
                "text/html; charset=utf-8",
                b"<style>body{margin:0}#v{display:block;width:64px;height:32px}</style>\
                  <video id='v' src='/voiced.mp4'></video>\
                  <script>\
                  const v = document.getElementById('v');\
                  v.addEventListener('loadedmetadata', () => {\
                    console.log('meta:' + v.videoWidth + 'x' + v.videoHeight + ':' + v.duration.toFixed(2));\
                  });\
                  </script>"
                    .to_vec(),
            )
            .expect("insert html");
        let mut browser = crate::with_desktop_media(ceri_engine::Browser::new(resources));
        browser
            .navigate("https://app.ceri.invalid/")
            .expect("navigate video page");
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
        while !browser
            .console_logs()
            .iter()
            .any(|line| line.starts_with("meta:"))
        {
            assert!(
                std::time::Instant::now() < deadline,
                "timed out waiting for video loadedmetadata; logs={:?}",
                browser.console_logs()
            );
            let _ = browser.pump();
            let _ = browser.advance_time(16);
            std::thread::sleep(std::time::Duration::from_millis(5));
        }
        assert!(
            browser
                .console_logs()
                .iter()
                .any(|line| line == "meta:64x32:1.00"),
            "unexpected metadata logs: {:?}",
            browser.console_logs()
        );
        let canvas = browser
            .paint(ceri_engine::Size {
                width: 64.0,
                height: 32.0,
            })
            .expect("paint video element");
        assert_eq!((canvas.width(), canvas.height()), (64, 32));
    }

    #[cfg(all(target_os = "linux", target_pointer_width = "64"))]
    #[test]
    fn linux_ffmpeg_preserves_webm_yuva420p_alpha_10bit_colorimetry_and_seek_bounds() {
        use super::platform::ffmpeg;
        use ceri_engine::VideoReader;
        use std::process::Command;

        if !ffmpeg::available() {
            return;
        }
        let has_cli = Command::new("ffmpeg")
            .arg("-version")
            .output()
            .is_ok_and(|out| out.status.success());
        if !has_cli {
            return;
        }

        let dir = std::env::temp_dir().join(format!(
            "ceri-ffmpeg-w7-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap_or_default()
                .as_nanos()
        ));
        std::fs::create_dir_all(&dir).expect("create temp media dir");

        // 1. generate a 48x32 vp9 yuva420p webm with opaque red left, translucent green middle,
        //    and fully transparent right strip
        let alpha_webm = dir.join("alpha.webm");
        let alpha_status = Command::new("ffmpeg")
            .args([
                "-y",
                "-loglevel",
                "error",
                "-f",
                "lavfi",
                "-i",
                "nullsrc=s=48x32:d=0.4:r=10,format=rgba,geq=\
                 r='if(lt(X,16),255,0)':\
                 g='if(gte(X,16)*lt(X,32),255,0)':\
                 b='if(gte(X,32),255,0)':\
                 a='if(lt(X,16),255,if(lt(X,32),128,0))',format=yuva420p",
                "-c:v",
                "libvpx-vp9",
                "-pix_fmt",
                "yuva420p",
                "-lossless",
                "1",
                "-auto-alt-ref",
                "0",
            ])
            .arg(&alpha_webm)
            .status()
            .expect("run ffmpeg alpha encode");
        assert!(alpha_status.success(), "ffmpeg alpha webm encode failed");

        let mut alpha_reader =
            ffmpeg::Video::open(&MediaSource::File(alpha_webm.clone())).expect("open alpha webm");
        let alpha_frame = alpha_reader
            .read()
            .expect("decode alpha frame")
            .expect("alpha frame 0");
        assert_eq!((alpha_frame.width, alpha_frame.height), (48, 32));
        let px = |x: usize, y: usize| -> [u8; 4] {
            let at = (y * 48 + x) * 4;
            [
                alpha_frame.bgra[at],
                alpha_frame.bgra[at + 1],
                alpha_frame.bgra[at + 2],
                alpha_frame.bgra[at + 3],
            ]
        };
        let left = px(8, 16);
        let mid = px(24, 16);
        let right = px(40, 16);
        assert!(
            left[3] >= 245 && left[2] >= 230,
            "opaque red left: {left:?}"
        );
        assert!(
            (110..=145).contains(&mid[3]) && mid[1] >= 220,
            "translucent green middle: {mid:?}"
        );
        assert!(right[3] <= 10, "transparent right strip: {right:?}");

        // end-to-end html <video> paint composites transparent right strip over blue page bg
        let mut resources = ceri_engine::ResourceBundle::default();
        resources
            .insert(
                "/alpha.webm",
                "video/webm",
                std::fs::read(&alpha_webm).expect("read alpha webm"),
            )
            .expect("insert alpha webm");
        resources
            .insert(
                "/index.html",
                "text/html; charset=utf-8",
                b"<style>html,body{margin:0;background:#0000ff}#v{display:block;width:48px;height:32px}</style>\
                  <video id='v' src='/alpha.webm' muted></video>\
                  <script>\
                  const v = document.getElementById('v');\
                  if (v.readyState >= 2) console.log('ready');\
                  v.addEventListener('loadeddata', () => console.log('ready'));\
                  v.addEventListener('loadedmetadata', () => console.log('meta:' + v.readyState));\
                  v.addEventListener('error', () => console.log('err:' + (v.error && v.error.message)));\
                  </script>"
                    .to_vec(),
            )
            .expect("insert html");
        let mut browser = ceri_engine::Browser::new(resources)
            .with_media_decoder(std::sync::Arc::new(DesktopVideo));
        browser
            .navigate("https://app.ceri.invalid/")
            .expect("navigate alpha page");
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
        while !browser.console_logs().iter().any(|l| l == "ready") {
            assert!(
                std::time::Instant::now() < deadline,
                "timed out waiting for alpha webm loadeddata; logs={:?}",
                browser.console_logs()
            );
            let _ = browser.pump();
            let _ = browser.advance_time(16);
            std::thread::sleep(std::time::Duration::from_millis(5));
        }
        let canvas = browser
            .paint(ceri_engine::Size {
                width: 48.0,
                height: 32.0,
            })
            .expect("paint alpha video");
        let rgba = canvas.rgba_pixels();
        let canvas_px = |x: usize, y: usize| -> [u8; 4] {
            let at = (y * 48 + x) * 4;
            [rgba[at], rgba[at + 1], rgba[at + 2], rgba[at + 3]]
        };
        let painted_left = canvas_px(8, 16);
        let painted_right = canvas_px(40, 16);
        assert!(
            painted_left[0] >= 220 && painted_left[2] <= 30,
            "opaque video left should stay red: {painted_left:?}"
        );
        assert!(
            painted_right[2] >= 220 && painted_right[0] <= 30,
            "transparent video right should reveal blue background: {painted_right:?}"
        );

        // 2. generate a 66x34 10-bit yuv420p10le bt.709 clip and verify accurate decode + seek
        let tenbit_webm = dir.join("tenbit.webm");
        let tenbit_status = Command::new("ffmpeg")
            .args([
                "-y",
                "-loglevel",
                "error",
                "-f",
                "lavfi",
                "-i",
                "color=c=white:s=66x34:d=0.6:r=10,format=yuv420p10le",
                "-c:v",
                "libvpx-vp9",
                "-profile:v",
                "2",
                "-pix_fmt",
                "yuv420p10le",
                "-colorspace",
                "bt709",
                "-color_trc",
                "bt709",
                "-color_primaries",
                "bt709",
                "-color_range",
                "tv",
                "-g",
                "3",
            ])
            .arg(&tenbit_webm)
            .status()
            .expect("run ffmpeg 10-bit encode");
        assert!(tenbit_status.success(), "ffmpeg 10-bit webm encode failed");

        let mut tenbit =
            ffmpeg::Video::open(&MediaSource::File(tenbit_webm.clone())).expect("open 10-bit webm");
        assert_eq!((tenbit.info().width, tenbit.info().height), (66, 34));
        let frame0 = tenbit.read().expect("10-bit frame 0").expect("present");
        assert_eq!(frame0.bgra.len(), 66 * 34 * 4);
        let mid_px = &frame0.bgra[(17 * 66 + 33) * 4..][..4];
        assert!(
            mid_px[0] >= 240 && mid_px[1] >= 240 && mid_px[2] >= 240 && mid_px[3] == 255,
            "10-bit bt.709 white frame expected ~255, got {mid_px:?}"
        );

        // backward seek, nan seek, and seek past eof stay clean and bounded
        tenbit.seek(0.4).expect("seek forward");
        let at_04 = tenbit.read().expect("read 0.4").expect("frame after 0.4");
        assert!(at_04.time <= 0.45, "{}", at_04.time);
        tenbit.seek(0.0).expect("backward seek to 0");
        let back0 = tenbit.read().expect("read 0").expect("frame 0");
        assert!(back0.time < 0.05, "{}", back0.time);
        tenbit.seek(f64::NAN).expect("nan seek clamps to 0");
        tenbit.seek(999.0).expect("seek past eof stays non-fatal");
        // draining after past-eof seek terminates promptly
        let mut drained = 0usize;
        while tenbit.read().expect("drain past eof").is_some() {
            drained += 1;
            assert!(drained <= 20, "drain after past-eof seek did not terminate");
        }

        // truncated container fails promptly without looping
        let mut raw = std::fs::read(&tenbit_webm).expect("read 10-bit bytes");
        raw.truncate(raw.len() / 3);
        let _ = ffmpeg::Video::open(&MediaSource::Bytes {
            body: raw.into(),
            mime_type: "video/webm".to_string(),
        });

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[cfg(all(target_os = "linux", target_pointer_width = "64"))]
    #[test]
    fn linux_vaapi_probe_and_software_decode_fallback() {
        use super::platform::ffmpeg;
        use ceri_engine::VideoReader;

        if !ffmpeg::available() {
            return;
        }
        let probe = ffmpeg::probe_vaapi();
        assert!(
            probe.ffmpeg_vaapi_type.is_some(),
            "libavutil 59 should expose va-api hwdevice type: {probe:?}"
        );
        assert!(
            probe.hw_device_ctx_offset.is_some(),
            "libavcodec 61 hw_device_ctx offset should resolve via av_opt_find: {probe:?}"
        );
        assert!(ffmpeg::decoder_name_supports_vaapi("h264"));
        assert!(!ffmpeg::decoder_name_supports_vaapi("rawvideo"));

        // bogus render node path must fail cleanly without panicking
        let missing = ffmpeg::probe_vaapi_device(Some("/dev/dri/ceri-missing-render-node"));
        assert!(!missing.device_ready);

        // decoding succeeds via va-api if hardware is present, or automatic software fallback otherwise
        let mp4_path: PathBuf = [env!("CARGO_MANIFEST_DIR"), "tests", "fixtures", "reel.mp4"]
            .iter()
            .collect();
        let mut reader =
            ffmpeg::Video::open(&MediaSource::File(mp4_path)).expect("open h264 fixture");
        if !probe.device_ready {
            assert!(!reader.uses_vaapi());
        }
        let frame = reader
            .read()
            .expect("decode first frame")
            .expect("frame 0 present");
        assert_eq!((frame.width, frame.height), (64, 32));
        assert_eq!(frame.bgra.len(), 64 * 32 * 4);
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn vaapi_render_node_enumeration_sorts_numerically_and_precedence_falls_back_cleanly() {
        use super::platform::ffmpeg;

        let dir = std::env::temp_dir().join(format!(
            "ceri-vaapi-enum-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap_or_default()
                .as_nanos()
        ));
        std::fs::create_dir_all(&dir).expect("create temp dri dir");
        for name in [
            "card0",
            "controlD64",
            "renderD",
            "renderDabc",
            "renderD1000",
            "renderD129",
            "renderD128",
            "renderD128a",
        ] {
            std::fs::write(dir.join(name), b"").expect("create mock dri node");
        }
        let enumerated = ffmpeg::enumerate_render_nodes_in(&dir);
        let _ = std::fs::remove_dir_all(&dir);

        let names: Vec<&str> = enumerated
            .iter()
            .filter_map(|p| std::path::Path::new(p).file_name()?.to_str())
            .collect();
        assert_eq!(names, vec!["renderD128", "renderD129", "renderD1000"]);

        // explicit device override takes precedence over env and enumerated render nodes
        assert_eq!(
            ffmpeg::select_vaapi_candidates(
                Some("/dev/dri/renderD129"),
                Some("/dev/dri/renderD128"),
                &enumerated
            ),
            vec!["/dev/dri/renderD129".to_string()]
        );
        // env override takes precedence over enumerated nodes when no explicit override is set
        assert_eq!(
            ffmpeg::select_vaapi_candidates(None, Some("/dev/dri/renderD130"), &enumerated),
            vec!["/dev/dri/renderD130".to_string()]
        );
        // blank override/env falls back to full numerically-sorted candidate list
        assert_eq!(
            ffmpeg::select_vaapi_candidates(Some("   "), Some(""), &enumerated),
            enumerated
        );

        let missing = ffmpeg::probe_vaapi_device(Some("/dev/dri/ceri-nonexistent-999"));
        assert!(!missing.device_ready);
        assert_eq!(
            missing.render_node.as_deref(),
            Some("/dev/dri/ceri-nonexistent-999")
        );
    }

    #[test]
    fn hdr_pq_and_hlg_10bit_unpackers_tone_map_accurately() {
        use super::hdr::{
            DEFAULT_PEAK_NITS, HdrSpec, HdrTransfer, unpack_p010le_hdr, unpack_yuv420p10le_hdr,
        };

        let (w, h) = (64u32, 16u32);
        let pq_luma: [u16; 8] = [118, 195, 333, 509, 572, 635, 722, 854];
        let mut y_10 = Vec::with_capacity(64 * 16 * 2);
        let mut y_p010 = Vec::with_capacity(64 * 16 * 2);
        for _ in 0..16 {
            for &luma in &pq_luma {
                for _ in 0..8 {
                    y_10.extend_from_slice(&luma.to_le_bytes());
                    y_p010.extend_from_slice(&(luma << 6).to_le_bytes());
                }
            }
        }
        let u_10: Vec<u8> = [512u16; 32 * 8]
            .into_iter()
            .flat_map(u16::to_le_bytes)
            .collect();
        let v_10 = u_10.clone();
        let uv_p010: Vec<u8> = [512u16 << 6; 64 * 8]
            .into_iter()
            .flat_map(u16::to_le_bytes)
            .collect();

        let pq_spec = HdrSpec {
            kr: 0.2627,
            kb: 0.0593,
            studio: true,
            bt2020_primaries: true,
            transfer: HdrTransfer::Pq,
            peak_nits: DEFAULT_PEAK_NITS,
        };
        let pq_planar = unpack_yuv420p10le_hdr(&y_10, 128, &u_10, 64, &v_10, 64, (w, h), pq_spec)
            .expect("planar pq unpack");
        let pq_semi = unpack_p010le_hdr(&y_p010, 128, &uv_p010, 128, (w, h), pq_spec)
            .expect("p010 pq unpack");
        assert_eq!(pq_planar, pq_semi);
        let chromium = [1u8, 8, 45, 135, 185, 223, 254, 255];
        for (band, &expected) in chromium.iter().enumerate() {
            let at = (8 * 64 + band * 8 + 4) * 4;
            let px = [pq_planar[at + 2], pq_planar[at + 1], pq_planar[at]];
            assert!(
                px.iter().all(|&c| c.abs_diff(expected) <= 3),
                "pq band {band} expected ~{expected}, got {px:?}"
            );
            assert_eq!(pq_planar[at + 3], 255);
        }

        // hlg 10-bit ramp: black (64), mid (502), 75% reference white (721 = 203 nits), peak (940)
        let hlg_luma: [u16; 8] = [64, 174, 283, 393, 502, 612, 721, 940];
        let mut hy_10 = Vec::with_capacity(64 * 16 * 2);
        let mut hy_p010 = Vec::with_capacity(64 * 16 * 2);
        for _ in 0..16 {
            for &luma in &hlg_luma {
                for _ in 0..8 {
                    hy_10.extend_from_slice(&luma.to_le_bytes());
                    hy_p010.extend_from_slice(&(luma << 6).to_le_bytes());
                }
            }
        }
        let hlg_spec = HdrSpec {
            transfer: HdrTransfer::Hlg,
            ..pq_spec
        };
        let hlg_planar =
            unpack_yuv420p10le_hdr(&hy_10, 128, &u_10, 64, &v_10, 64, (w, h), hlg_spec)
                .expect("planar hlg unpack");
        let hlg_semi = unpack_p010le_hdr(&hy_p010, 128, &uv_p010, 128, (w, h), hlg_spec)
            .expect("p010 hlg unpack");
        assert_eq!(hlg_planar, hlg_semi);
        let hlg_vals: Vec<u8> = (0..8)
            .map(|band| {
                let at = (8 * 64 + band * 8 + 4) * 4;
                assert_eq!(hlg_planar[at], hlg_planar[at + 1]);
                assert_eq!(hlg_planar[at], hlg_planar[at + 2]);
                hlg_planar[at + 2]
            })
            .collect();
        assert_eq!(hlg_vals[0], 0);
        assert!(hlg_vals.windows(2).all(|w| w[0] < w[1]), "{hlg_vals:?}");
        assert!((180..=195).contains(&hlg_vals[6]), "{hlg_vals:?}");
        assert!(hlg_vals[7] >= 253, "{hlg_vals:?}");
    }

    #[cfg(all(target_os = "linux", target_pointer_width = "64"))]
    #[test]
    fn linux_ffmpeg_tone_maps_hdr10_pq_and_hlg_to_sdr() {
        use super::platform::ffmpeg;
        use ceri_engine::VideoReader;
        use std::process::Command;

        if !ffmpeg::available() {
            return;
        }
        // decode pq.mp4 and verify chromium sdr tone-map band parity
        let pq_path: PathBuf = [env!("CARGO_MANIFEST_DIR"), "tests", "fixtures", "pq.mp4"]
            .iter()
            .collect();
        let mut pq = ffmpeg::Video::open(&MediaSource::File(pq_path)).expect("open pq.mp4");
        assert_eq!((pq.info().width, pq.info().height), (256, 144));
        let frame = pq.read().expect("decode pq frame").expect("frame 0");
        assert_eq!(frame.bgra.len(), 256 * 144 * 4);
        let chromium = [1u8, 8, 45, 135, 185, 223, 254, 255];
        let bands: Vec<[u8; 3]> = (0..8)
            .map(|band| {
                let at = (72 * 256 + band * 32 + 16) * 4;
                assert_eq!(frame.bgra[at + 3], 255);
                [frame.bgra[at + 2], frame.bgra[at + 1], frame.bgra[at]]
            })
            .collect();
        for (index, (band, &expected)) in bands.iter().zip(&chromium).enumerate() {
            assert!(
                band.iter().all(|&ch| ch.abs_diff(expected) <= 4),
                "linux pq.mp4 band {index} expected ~{expected}, got {band:?} (all={bands:?})"
            );
        }

        // synthesize a 10-bit yuv420p10le hlg (arib std-b67) bt.2020 clip via ffmpeg
        let has_cli = Command::new("ffmpeg")
            .arg("-version")
            .output()
            .is_ok_and(|out| out.status.success());
        if !has_cli {
            return;
        }
        let dir = std::env::temp_dir().join(format!(
            "ceri-hlg-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap_or_default()
                .as_nanos()
        ));
        std::fs::create_dir_all(&dir).expect("create temp hlg dir");
        let hlg_webm = dir.join("hlg.webm");
        let status = Command::new("ffmpeg")
            .args([
                "-y",
                "-loglevel",
                "error",
                "-f",
                "lavfi",
                "-i",
                "nullsrc=s=128x32:d=0.3:r=10,format=yuv420p10le,geq=\
                 lum='if(lt(X,32),64,if(lt(X,64),502,if(lt(X,96),721,940)))':\
                 cb='512':cr='512'",
                "-c:v",
                "libvpx-vp9",
                "-profile:v",
                "2",
                "-lossless",
                "1",
                "-pix_fmt",
                "yuv420p10le",
                "-color_primaries",
                "bt2020",
                "-color_trc",
                "arib-std-b67",
                "-colorspace",
                "bt2020nc",
                "-color_range",
                "tv",
            ])
            .arg(&hlg_webm)
            .status()
            .expect("run ffmpeg hlg encode");
        assert!(status.success(), "ffmpeg hlg encode failed");

        let mut hlg = ffmpeg::Video::open(&MediaSource::File(hlg_webm)).expect("open hlg.webm");
        let hlg_frame = hlg.read().expect("decode hlg frame").expect("hlg frame 0");
        let sample = |x: usize| -> [u8; 3] {
            let at = (16 * 128 + x) * 4;
            assert_eq!(hlg_frame.bgra[at + 3], 255);
            [
                hlg_frame.bgra[at + 2],
                hlg_frame.bgra[at + 1],
                hlg_frame.bgra[at],
            ]
        };
        let b0 = sample(16);
        let b1 = sample(48);
        let b2 = sample(80);
        let b3 = sample(112);
        assert!(b0[0] <= 2, "hlg black expected ~0, got {b0:?}");
        assert!(
            b0[0] < b1[0] && b1[0] < b2[0] && b2[0] < b3[0],
            "hlg bands should ascend monotonically: {b0:?} {b1:?} {b2:?} {b3:?}"
        );
        assert!(
            (180..=196).contains(&b2[0])
                && b2[0].abs_diff(b2[1]) <= 2
                && b2[0].abs_diff(b2[2]) <= 2,
            "75% hlg diffuse white expected ~188 neutral grey, got {b2:?}"
        );
        assert!(b3[0] >= 250, "100% hlg peak expected ~255, got {b3:?}");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[cfg_attr(debug_assertions, inline(never))]
    fn encode_test_h264_packets(
        platform: std::sync::Arc<DesktopVideo>,
    ) -> Vec<ceri_engine::EncodedVideoPacket> {
        use ceri_engine::{VideoEncodeOptions, VideoEncoderConfig, VideoEncoderHost, VideoFrame};
        use std::time::Duration;

        let encoder = VideoEncoderHost::new(platform, None);
        encoder
            .configure(VideoEncoderConfig::new("avc1.42e01e", 64, 64))
            .expect("configure h264 encoder");
        let colors = [
            (20u8, 20u8, 230u8),
            (20, 20, 230),
            (20, 220, 20),
            (20, 220, 20),
            (230, 30, 20),
            (230, 30, 20),
        ];
        for (idx, &(b, g, r)) in colors.iter().enumerate() {
            let mut bgra = Vec::with_capacity(64 * 64 * 4);
            for _ in 0..(64 * 64) {
                bgra.extend_from_slice(&[b, g, r, 255]);
            }
            encoder
                .encode(
                    VideoFrame {
                        time: 0.0,
                        width: 64,
                        height: 64,
                        bgra,
                        surface: None,
                    },
                    idx as i64 * 33_333,
                    Some(33_333),
                    VideoEncodeOptions {
                        key_frame: idx == 0 || idx == 3,
                    },
                )
                .expect("enqueue h264 frame");
        }
        let ftok = encoder.flush().expect("flush h264");
        encoder
            .wait_flush(ftok, Duration::from_secs(10))
            .expect("wait h264 flush");
        encoder.drain_packets()
    }

    #[cfg_attr(debug_assertions, inline(never))]
    fn encode_test_audio_packets(
        platform: std::sync::Arc<DesktopVideo>,
        codec: &str,
    ) -> Vec<ceri_engine::EncodedAudioPacket> {
        use ceri_engine::{AudioEncoderConfig, AudioEncoderHost, DecodedAudioData};
        use std::time::Duration;

        let sample_rate = 48_000u32;
        let channels = 2u32;
        let encoder = AudioEncoderHost::new(platform, None);
        encoder
            .configure(AudioEncoderConfig::new(codec, sample_rate, channels))
            .expect("configure audio encoder");
        let chunk_frames = 2_400usize;
        for block in 0..10usize {
            let mut pcm = Vec::with_capacity(chunk_frames * channels as usize);
            let base = block * chunk_frames;
            for i in 0..chunk_frames {
                let t = (base + i) as f64 / f64::from(sample_rate);
                let sample = (std::f64::consts::TAU * 440.0 * t).sin() as f32 * 0.5;
                pcm.push(sample);
                pcm.push(sample);
            }
            let ts_us = (base as i64 * 1_000_000) / i64::from(sample_rate);
            let data = DecodedAudioData::from_interleaved(ts_us, sample_rate, channels, pcm);
            encoder.encode(data).expect("enqueue audio block");
        }
        let ftok = encoder.flush().expect("flush audio");
        encoder
            .wait_flush(ftok, Duration::from_secs(10))
            .expect("wait audio flush");
        encoder.drain_packets()
    }

    #[cfg_attr(debug_assertions, inline(never))]
    fn assert_440hz_tone_samples(samples: &[f32], sample_rate: u32, label: &str) {
        assert!(
            samples.len() >= 12_000,
            "{label}: expected >= 12k samples, got {}",
            samples.len()
        );
        let start = samples.len().min(3_000);
        let end = samples.len().min(start + 10_000);
        let mid = &samples[start..end];
        let rms = (mid
            .iter()
            .map(|&s| f64::from(s) * f64::from(s))
            .sum::<f64>()
            / mid.len() as f64)
            .sqrt();
        assert!(
            (rms - 0.354).abs() < 0.14,
            "{label}: expected ~0.354 rms sine wave, got {rms}"
        );
        let goertzel = |freq_hz: f64| -> f64 {
            let coeff = 2.0 * (std::f64::consts::TAU * freq_hz / f64::from(sample_rate)).cos();
            let (mut s1, mut s2) = (0.0f64, 0.0f64);
            for &sample in mid {
                let s0 = f64::from(sample) + coeff * s1 - s2;
                s2 = s1;
                s1 = s0;
            }
            (s1 * s1 + s2 * s2 - coeff * s1 * s2).max(0.0).sqrt()
        };
        let tone_440 = goertzel(440.0);
        let tone_1000 = goertzel(1_000.0);
        assert!(
            tone_440 > tone_1000 * 6.0,
            "{label}: expected 440 hz energy ({tone_440}) >> 1000 hz ({tone_1000})"
        );
    }

    #[cfg_attr(debug_assertions, inline(never))]
    fn assert_red_to_blue_frames(frames: &[ceri_engine::VideoFrame], label: &str) {
        assert!(
            frames.len() >= 4,
            "{label}: expected >= 4 decoded frames, got {}",
            frames.len()
        );
        let avg_bgr = |frame: &ceri_engine::VideoFrame| -> (f64, f64, f64) {
            let owned;
            let bgra: &[u8] = if !frame.bgra.is_empty() {
                &frame.bgra
            } else {
                owned = frame
                    .surface
                    .as_ref()
                    .expect("video frame must carry bgra or gpu surface")
                    .read()
                    .expect("gpu surface readback");
                &owned
            };
            let mut sum = (0.0f64, 0.0f64, 0.0f64);
            let n = (bgra.len() / 4).max(1) as f64;
            for px in bgra.as_chunks::<4>().0 {
                sum.0 += f64::from(px[0]);
                sum.1 += f64::from(px[1]);
                sum.2 += f64::from(px[2]);
            }
            (sum.0 / n, sum.1 / n, sum.2 / n)
        };
        assert_eq!((frames[0].width, frames[0].height), (64, 64));
        let first = avg_bgr(&frames[0]);
        let last = avg_bgr(frames.last().expect("last frame"));
        assert!(
            first.2 > first.0 + 100.0 && first.2 > first.1 + 100.0,
            "{label}: first frame expected red, got bgr={first:?}"
        );
        assert!(
            last.0 > last.2 + 100.0 && last.0 > last.1 + 100.0,
            "{label}: last frame expected blue, got bgr={last:?}"
        );
    }

    #[cfg_attr(debug_assertions, inline(never))]
    fn verify_mp4_container_with_platform_readers(mp4: &[u8]) {
        use ceri_engine::MediaDecoder;

        let source = MediaSource::Bytes {
            body: mp4.to_vec().into(),
            mime_type: "video/mp4".to_string(),
        };
        let mut vreader = DesktopVideo
            .open(&source)
            .expect("platform DesktopVideo must open muxed mp4 video");
        let info = vreader.info();
        assert_eq!((info.width, info.height), (64, 64));
        let mut frames = Vec::new();
        while let Some(frame) = vreader.read().expect("read muxed mp4 video frame") {
            frames.push(frame);
        }
        assert_red_to_blue_frames(&frames, "platform mp4 reader");

        let mut areader = DesktopVideo
            .open_audio(&source)
            .expect("platform DesktopVideo must open muxed mp4 audio");
        let ainfo = areader.info();
        assert_eq!(ainfo.rate, 48_000);
        assert_eq!(ainfo.channels, 2);
        let mut left = Vec::new();
        while let Some(chunk) = areader.read().expect("read muxed mp4 audio chunk") {
            for frame in chunk.samples.as_chunks::<2>().0 {
                left.push(frame[0]);
            }
        }
        assert_440hz_tone_samples(&left, 48_000, "platform mp4 audio reader");
    }

    #[test]
    fn media_recorder_mp4_encode_mux_demux_decode_roundtrip() {
        if host_lacks_codecs() {
            return;
        }
        use ceri_engine::{AudioDecoderQueue, MediaEncoder, VideoDecoderQueue};
        use std::sync::Arc;
        use std::time::Duration;

        let platform = Arc::new(DesktopVideo);
        let matrix = platform.encoder_capability_matrix();
        assert!(
            matrix.h264.available() && matrix.aac.available(),
            "platform must expose h264 and aac encoders: {matrix:?}"
        );

        let video_packets = encode_test_h264_packets(platform.clone());
        let audio_packets = encode_test_audio_packets(platform.clone(), "mp4a.40.2");
        assert!(video_packets.len() >= 4);
        assert!(audio_packets.len() >= 10);

        let mut recorder =
            MediaSource::media_recorder("video/mp4; codecs=\"avc1.42e01e, mp4a.40.2\"")
                .expect("mp4 recorder");
        recorder.start().expect("start mp4 recorder");
        for pkt in &video_packets {
            recorder.push_video_packet(pkt).expect("push video");
        }
        for pkt in &audio_packets {
            recorder.push_audio_packet(pkt).expect("push audio");
        }
        let mp4 = recorder.stop().expect("finalize mp4");

        // round-trip 1: pure-rust demuxer into webcodecs video and audio decoder queues
        let demuxed = MediaSource::demux_bytes(&mp4).expect("demux mp4");
        let vcfg = demuxed.video_config.expect("demuxed video config");
        let acfg = demuxed.audio_config.expect("demuxed audio config");
        assert!(vcfg.description.is_some(), "avcc extradata populated");
        assert!(acfg.description.is_some(), "esds asc extradata populated");

        let vdec = VideoDecoderQueue::new(platform.clone(), None);
        vdec.configure(vcfg).expect("configure video decoder");
        for chunk in demuxed.video_chunks {
            vdec.decode(chunk).expect("decode demuxed h264 chunk");
        }
        let vtok = vdec.flush().expect("flush vdec");
        vdec.wait_flush(vtok, Duration::from_secs(10))
            .expect("wait vdec");
        let decoded_video: Vec<_> = vdec.drain_frames().into_iter().map(|d| d.frame).collect();
        assert_red_to_blue_frames(&decoded_video, "demuxed mp4 video queue");

        let adec = AudioDecoderQueue::new(platform, None);
        adec.configure(acfg).expect("configure audio decoder");
        for chunk in demuxed.audio_chunks {
            adec.decode(chunk).expect("decode demuxed aac chunk");
        }
        let atok = adec.flush().expect("flush adec");
        adec.wait_flush(atok, Duration::from_secs(10))
            .expect("wait adec");
        let mut left = Vec::new();
        for block in adec.drain_data() {
            let mut ch0 = vec![0.0f32; block.number_of_frames as usize];
            block.copy_to_channel(0, &mut ch0).expect("copy ch0");
            left.extend_from_slice(&ch0);
        }
        assert_440hz_tone_samples(&left, 48_000, "demuxed mp4 audio queue");

        // round-trip 2: real platform container reader (windows mf / linux ffmpeg)
        verify_mp4_container_with_platform_readers(&mp4);
    }

    #[test]
    fn a_page_records_its_canvas_and_sound_into_a_playable_mp4() {
        if host_lacks_codecs() {
            return;
        }
        use std::sync::Arc;
        use std::time::{Duration, Instant};

        let mut resources = ceri_engine::ResourceBundle::default();
        resources
            .insert(
                "/index.html",
                "text/html; charset=utf-8",
                b"<canvas id='c' width='64' height='64'></canvas>\
                  <script>\
                  const paint = c.getContext('2d');\
                  const fill = (color) => { paint.fillStyle = color; paint.fillRect(0, 0, 64, 64); };\
                  fill('#ff0000');\
                  const audio = new AudioContext({ sampleRate: 48000 });\
                  const tone = audio.createOscillator(), half = audio.createGain();\
                  const out = audio.createMediaStreamDestination();\
                  tone.frequency.value = 440; half.gain.value = 0.5;\
                  tone.connect(half).connect(out); tone.start();\
                  const tracks = [...c.captureStream(30).getTracks(), ...out.stream.getTracks()];\
                  const recorder = new MediaRecorder(new MediaStream(tracks), {\
                    mimeType: 'video/mp4; codecs=\"avc1.42E01E, mp4a.40.2\"' });\
                  const pieces = [];\
                  recorder.onerror = (e) => console.log('error ' + e.error);\
                  recorder.ondataavailable = (e) => { if (e.data.size) pieces.push(e.data); };\
                  recorder.onstop = async () => {\
                    const file = new Uint8Array(await new Blob(pieces).arrayBuffer());\
                    console.log('pieces ' + pieces.length);\
                    console.log('file ' + file.toHex());\
                  };\
                  recorder.start(200);\
                  setTimeout(() => fill('#0000ff'), 600);\
                  setTimeout(() => recorder.stop(), 1200);\
                  </script>"
                    .to_vec(),
            )
            .expect("insert html");
        let mut browser = ceri_engine::Browser::new(resources)
            .with_media_decoder(Arc::new(DesktopVideo))
            .with_media_encoder(Arc::new(DesktopVideo));
        browser
            .navigate("https://app.ceri.invalid/")
            .expect("navigate recorder page");
        let started = Instant::now();
        let mut told = 0;
        let logged = |browser: &mut ceri_engine::Browser, prefix: &str| {
            browser
                .console_logs()
                .iter()
                .find_map(|line| line.strip_prefix(prefix).map(str::to_string))
        };
        let file = loop {
            if let Some(file) = logged(&mut browser, "file ") {
                break file;
            }
            assert!(
                started.elapsed() < Duration::from_secs(20),
                "the recording never finished: {:?}",
                browser.console_logs()
            );
            std::thread::sleep(Duration::from_millis(5));
            let now = started.elapsed().as_millis() as u64;
            let _ = browser.advance_time(now - told);
            told = now;
            let _ = browser.pump();
        };
        assert_eq!(logged(&mut browser, "error "), None);
        let pieces: usize = logged(&mut browser, "pieces ").unwrap().parse().unwrap();
        assert!(pieces >= 3, "a timeslice splits the file: {pieces} pieces");
        let mp4: Vec<u8> = file
            .as_bytes()
            .as_chunks::<2>()
            .0
            .iter()
            .map(|pair| u8::from_str_radix(std::str::from_utf8(pair).unwrap(), 16).unwrap())
            .collect();

        let demuxed = MediaSource::demux_bytes(&mp4).expect("demux the recording");
        assert!(
            demuxed.video_chunks.is_sorted_by_key(|c| c.timestamp_us),
            "frames are stored in display order"
        );
        let video_end = demuxed.video_chunks.last().unwrap().timestamp_us;
        let audio_end = demuxed.audio_chunks.last().unwrap().timestamp_us;
        assert!(
            (900_000..2_000_000).contains(&video_end) && (video_end - audio_end).abs() < 250_000,
            "picture and sound cover the same time: {video_end} and {audio_end}"
        );
        verify_mp4_container_with_platform_readers(&mp4);
    }

    #[test]
    fn media_recorder_webm_opus_and_wav_roundtrip() {
        use ceri_engine::{AudioDecoderQueue, DecodedAudioData, MediaDecoder, MediaEncoder};
        use std::sync::Arc;
        use std::time::Duration;

        let sample_rate = 48_000u32;
        let frames = 24_000usize;
        let mut pcm = Vec::with_capacity(frames * 2);
        for i in 0..frames {
            let t = i as f64 / f64::from(sample_rate);
            let s = (std::f64::consts::TAU * 440.0 * t).sin() as f32 * 0.5;
            pcm.push(s);
            pcm.push(s);
        }

        // wav recorder into pure-rust demuxer and platform desktop audio reader
        let mut wav_rec = MediaSource::media_recorder("audio/wav").expect("wav recorder");
        wav_rec.start().expect("start wav");
        wav_rec
            .push_pcm_audio(&DecodedAudioData::from_interleaved(0, sample_rate, 2, pcm))
            .expect("push wav pcm");
        let wav_bytes = wav_rec.stop().expect("stop wav");

        let demuxed_wav = MediaSource::demux_bytes(&wav_bytes).expect("demux wav");
        let decoded_pcm = demuxed_wav.pcm_audio.expect("wav pcm");
        let mut wav_left = vec![0.0f32; decoded_pcm.number_of_frames as usize];
        decoded_pcm
            .copy_to_channel(0, &mut wav_left)
            .expect("copy wav ch0");
        assert_440hz_tone_samples(&wav_left, sample_rate, "demuxed wav");

        let wav_source = MediaSource::Bytes {
            body: wav_bytes.into(),
            mime_type: "audio/wav".to_string(),
        };
        let mut wav_reader = DesktopVideo
            .open_audio(&wav_source)
            .expect("platform open wav");
        let mut os_wav_left = Vec::new();
        while let Some(chunk) = wav_reader.read().expect("read wav chunk") {
            for frame in chunk.samples.as_chunks::<2>().0 {
                os_wav_left.push(frame[0]);
            }
        }
        assert_440hz_tone_samples(&os_wav_left, sample_rate, "platform wav reader");

        // opus webm recorder into demuxer, audio decoder queue, and platform reader when available
        let platform = Arc::new(DesktopVideo);
        if platform.encoder_capability_matrix().opus.available() {
            let packets = encode_test_audio_packets(platform.clone(), "opus");
            assert!(packets.len() >= 10);
            let mut webm_rec =
                MediaSource::media_recorder("audio/webm; codecs=opus").expect("webm recorder");
            webm_rec.start().expect("start webm");
            for pkt in &packets {
                webm_rec.push_audio_packet(pkt).expect("push opus");
            }
            let webm_bytes = webm_rec.stop().expect("stop webm");

            let demuxed = MediaSource::demux_bytes(&webm_bytes).expect("demux webm");
            let acfg = demuxed.audio_config.expect("demuxed opus config");
            let adec = AudioDecoderQueue::new(platform, None);
            adec.configure(acfg).expect("configure opus decoder");
            for chunk in demuxed.audio_chunks {
                adec.decode(chunk).expect("decode demuxed opus");
            }
            let tok = adec.flush().expect("flush opus");
            adec.wait_flush(tok, Duration::from_secs(10))
                .expect("wait opus");
            let mut left = Vec::new();
            for block in adec.drain_data() {
                let mut ch0 = vec![0.0f32; block.number_of_frames as usize];
                block.copy_to_channel(0, &mut ch0).expect("copy opus ch0");
                left.extend_from_slice(&ch0);
            }
            assert_440hz_tone_samples(&left, sample_rate, "demuxed webm opus queue");

            let webm_source = MediaSource::Bytes {
                body: webm_bytes.into(),
                mime_type: "audio/webm".to_string(),
            };
            let mut webm_reader = DesktopVideo
                .open_audio(&webm_source)
                .expect("platform open muxed webm");
            let mut os_opus_left = Vec::new();
            while let Some(chunk) = webm_reader.read().expect("read webm audio") {
                for frame in chunk.samples.as_chunks::<2>().0 {
                    os_opus_left.push(frame[0]);
                }
            }
            assert_440hz_tone_samples(&os_opus_left, sample_rate, "platform webm opus reader");
        }
    }

    #[cfg_attr(debug_assertions, inline(never))]
    fn encode_solid_video_segment(
        encoder: &ceri_engine::VideoEncoderHost,
        codec: &str,
        width: u32,
        height: u32,
        bgra: [u8; 4],
        start_ts_us: i64,
        count: usize,
    ) -> Vec<ceri_engine::EncodedVideoPacket> {
        use ceri_engine::{VideoEncodeOptions, VideoEncoderConfig, VideoFrame};
        use std::time::Duration;

        let mut cfg = VideoEncoderConfig::new(codec, width, height);
        cfg.framerate = Some(30.0);
        cfg.bitrate = Some(400_000);
        encoder.configure(cfg).expect("configure video segment");
        let pixels: Vec<u8> = bgra.repeat((width * height) as usize);
        for i in 0..count {
            let ts = start_ts_us + i as i64 * 33_333;
            let frame = VideoFrame {
                time: ts as f64 / 1_000_000.0,
                width,
                height,
                bgra: pixels.clone(),
                surface: None,
            };
            encoder
                .encode(
                    frame,
                    ts,
                    Some(33_333),
                    VideoEncodeOptions { key_frame: i == 0 },
                )
                .expect("enqueue segment frame");
        }
        let tok = encoder.flush().expect("flush video segment");
        encoder
            .wait_flush(tok, Duration::from_secs(10))
            .expect("wait segment flush");
        encoder.drain_packets()
    }

    #[cfg_attr(debug_assertions, inline(never))]
    fn decode_segment_and_assert_color(
        decoder: &ceri_engine::VideoDecoderQueue,
        packets: &[ceri_engine::EncodedVideoPacket],
        expected_dim: (u32, u32),
        expect_red: bool,
        label: &str,
    ) {
        use std::time::Duration;

        let dcfg = packets
            .iter()
            .find_map(|p| p.decoder_config.clone())
            .expect("segment must provide decoder config");
        decoder.configure(dcfg).expect("configure decoder segment");
        for pkt in packets {
            decoder.decode(pkt.chunk.clone()).expect("decode chunk");
        }
        let tok = decoder.flush().expect("flush decoder segment");
        decoder
            .wait_flush(tok, Duration::from_secs(10))
            .expect("wait decoder segment");
        let frames = decoder.drain_frames();
        assert!(
            frames.len() >= 3,
            "{label}: expected >= 3 frames, got {}",
            frames.len()
        );
        assert_eq!(
            (frames[0].frame.width, frames[0].frame.height),
            expected_dim,
            "{label}: resolution mismatch"
        );
        let f = &frames[0].frame;
        let owned;
        let bgra: &[u8] = if !f.bgra.is_empty() {
            &f.bgra
        } else {
            owned = f
                .surface
                .as_ref()
                .expect("frame surface")
                .read()
                .expect("surface read");
            &owned
        };
        let mut sum = (0.0f64, 0.0f64, 0.0f64);
        let n = (bgra.len() / 4).max(1) as f64;
        for px in bgra.as_chunks::<4>().0 {
            sum.0 += f64::from(px[0]);
            sum.1 += f64::from(px[1]);
            sum.2 += f64::from(px[2]);
        }
        let bgr = (sum.0 / n, sum.1 / n, sum.2 / n);
        if expect_red {
            assert!(
                bgr.2 > bgr.0 + 100.0 && bgr.2 > bgr.1 + 100.0,
                "{label}: expected red, got {bgr:?}"
            );
        } else {
            assert!(
                bgr.0 > bgr.2 + 100.0 && bgr.0 > bgr.1 + 100.0,
                "{label}: expected blue, got {bgr:?}"
            );
        }
    }

    #[test]
    fn video_encoder_decoder_midstream_resolution_change_and_recovery() {
        if host_lacks_codecs() {
            return;
        }
        use ceri_engine::{MediaEncoder, VideoDecoderQueue, VideoEncoderHost};
        use std::sync::Arc;

        let platform = Arc::new(DesktopVideo);
        assert!(platform.encoder_capability_matrix().h264.available());

        // reuse one encoder and one decoder across a mid-stream 64x64 -> 128x96 resolution switch
        let encoder = VideoEncoderHost::new(platform.clone(), None);
        let seg1 =
            encode_solid_video_segment(&encoder, "avc1.42e01e", 64, 64, [20, 20, 230, 255], 0, 4);
        let seg2 = encode_solid_video_segment(
            &encoder,
            "avc1.42e01e",
            128,
            96,
            [230, 40, 20, 255],
            200_000,
            4,
        );
        encoder.close();
        assert!(seg1.len() >= 3 && seg2.len() >= 3);

        let decoder = VideoDecoderQueue::new(platform, None);
        decode_segment_and_assert_color(&decoder, &seg1, (64, 64), true, "midstream 64x64 red");
        decode_segment_and_assert_color(&decoder, &seg2, (128, 96), false, "midstream 128x96 blue");
        decoder.close();
    }

    #[cfg_attr(debug_assertions, inline(never))]
    fn assert_webm_vp9_opus_container_and_truncated_recovery() {
        use ceri_engine::{
            EncodedAudioChunk, EncodedAudioPacket, EncodedChunkKind, EncodedVideoChunk,
            EncodedVideoPacket, MediaBytes, MediaCodec, VideoDecoderConfig,
        };

        // mux vp9 keyframes across a mid-stream resolution switch + opus audio into webm
        let mut mux = MediaSource::webm_muxer();
        mux.add_video_track(MediaCodec::Vp9, 64, 64, None)
            .expect("add vp9 track");
        mux.add_audio_track(MediaCodec::Opus, 48_000, 2, None)
            .expect("add opus track");

        for i in 0..4i64 {
            let mut vpkt = EncodedVideoPacket {
                chunk: EncodedVideoChunk {
                    kind: if i % 2 == 0 {
                        EncodedChunkKind::Key
                    } else {
                        EncodedChunkKind::Delta
                    },
                    timestamp_us: i * 33_000,
                    duration_us: Some(33_000),
                    data: MediaBytes::from(vec![0x82, 0x49, 0x83, 0x42, i as u8]),
                },
                decoder_config: None,
            };
            if i == 2 {
                let mut resized = VideoDecoderConfig::new("vp09.00.10.08");
                resized.coded_width = Some(128);
                resized.coded_height = Some(96);
                vpkt.decoder_config = Some(resized);
            }
            mux.write_video_packet(&vpkt).expect("write vp9 pkt");
            mux.write_audio_packet(&EncodedAudioPacket {
                chunk: EncodedAudioChunk {
                    kind: EncodedChunkKind::Key,
                    timestamp_us: i * 20_000,
                    duration_us: Some(20_000),
                    data: MediaBytes::from(vec![0xFC, 0x10, 0x20, i as u8]),
                },
                decoder_config: None,
            })
            .expect("write opus pkt");
        }
        let webm = mux.finish().expect("finish vp9+opus webm");
        let demuxed = MediaSource::demux_bytes(&webm).expect("demux vp9+opus webm");
        assert_eq!(demuxed.video_chunks.len(), 4);
        assert_eq!(demuxed.audio_chunks.len(), 4);
        assert_eq!(
            demuxed.video_config.as_ref().unwrap().codec,
            "vp09.00.10.08"
        );
        assert_eq!(demuxed.audio_config.as_ref().unwrap().codec, "opus");

        // truncated webm prefixes fail or recover cleanly without panic
        for cut in [4usize, 16, webm.len() / 2, webm.len().saturating_sub(3)] {
            let _ = MediaSource::demux_bytes(&webm[..cut.min(webm.len())]);
        }
    }

    #[test]
    fn webm_vp9_and_opus_mux_demux_decode_recovery() {
        use ceri_engine::{AudioDecoderQueue, MediaEncoder, VideoDecoderQueue, VideoEncoderHost};
        use std::sync::Arc;
        use std::time::Duration;

        assert_webm_vp9_opus_container_and_truncated_recovery();

        // exercise live platform vp9 + opus encode -> webm mux -> demux -> decode when available
        let platform = Arc::new(DesktopVideo);
        let matrix = platform.encoder_capability_matrix();
        if matrix.vp9.available() && matrix.opus.available() {
            let venc = VideoEncoderHost::new(platform.clone(), None);
            let vpkts = encode_solid_video_segment(
                &venc,
                "vp09.00.10.08",
                64,
                64,
                [20, 20, 230, 255],
                0,
                4,
            );
            venc.close();
            let apkts = encode_test_audio_packets(platform.clone(), "opus");
            if vpkts.len() >= 3 && apkts.len() >= 10 {
                let mut rec =
                    MediaSource::media_recorder("video/webm; codecs=\"vp09.00.10.08, opus\"")
                        .expect("vp9+opus webm recorder");
                rec.start().expect("start vp9+opus");
                for p in &vpkts {
                    rec.push_video_packet(p).expect("push vp9");
                }
                for p in &apkts {
                    rec.push_audio_packet(p).expect("push opus");
                }
                let bytes = rec.stop().expect("stop vp9+opus");
                let demuxed = MediaSource::demux_bytes(&bytes).expect("demux live vp9+opus");
                if let Some(vcfg) = demuxed.video_config {
                    let vdec = VideoDecoderQueue::new(platform.clone(), None);
                    if vdec.is_config_supported(&vcfg).supported {
                        vdec.configure(vcfg).expect("configure vp9 decoder");
                        for c in demuxed.video_chunks {
                            vdec.decode(c).expect("decode vp9");
                        }
                        let tok = vdec.flush().expect("flush vp9");
                        vdec.wait_flush(tok, Duration::from_secs(10))
                            .expect("wait vp9");
                        let frames = vdec.drain_frames();
                        assert!(frames.len() >= 3);
                        assert_eq!((frames[0].frame.width, frames[0].frame.height), (64, 64));
                    }
                    vdec.close();
                }
                if let Some(acfg) = demuxed.audio_config {
                    let adec = AudioDecoderQueue::new(platform, None);
                    adec.configure(acfg).expect("configure opus");
                    for c in demuxed.audio_chunks {
                        adec.decode(c).expect("decode opus");
                    }
                    let tok = adec.flush().expect("flush opus");
                    adec.wait_flush(tok, Duration::from_secs(10))
                        .expect("wait opus");
                    let mut left = Vec::new();
                    for blk in adec.drain_data() {
                        let mut ch0 = vec![0.0f32; blk.number_of_frames as usize];
                        blk.copy_to_channel(0, &mut ch0).expect("copy ch0");
                        left.extend_from_slice(&ch0);
                    }
                    assert_440hz_tone_samples(&left, 48_000, "live webm vp9+opus audio");
                }
            }
        }
    }
}
