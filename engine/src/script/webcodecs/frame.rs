// VideoFrame and VideoColorSpace: pictures from buffers, canvases, images, videos and frames

use super::*;
use crate::script::canvas::{FramePicture, is_html};

#[derive(Clone, Copy)]
pub(in crate::script) enum FrameMember {
    Constructor,
    Format,
    CodedWidth,
    CodedHeight,
    DisplayWidth,
    DisplayHeight,
    CodedRect,
    VisibleRect,
    ColorSpace,
    Timestamp,
    Duration,
    AllocationSize,
    CopyTo,
    Clone,
    Close,
}

#[derive(Clone, Copy)]
pub(in crate::script) enum ColorSpaceMember {
    Constructor,
    Primaries,
    Transfer,
    Matrix,
    FullRange,
    ToJson,
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum PixelFormat {
    I420,
    I420A,
    I422,
    I444,
    Nv12,
    Rgba,
    Rgbx,
    Bgra,
    Bgrx,
}

// bytes per sample, and the pixels a sample covers across and down
struct Plane(usize, usize, usize);

impl Plane {
    fn row_bytes(&self, width: usize) -> usize {
        width.div_ceil(self.1) * self.0
    }

    fn rows(&self, height: usize) -> usize {
        height.div_ceil(self.2)
    }
}

// where each plane starts and how far apart its rows are
type Layout = Vec<(usize, usize)>;

impl PixelFormat {
    const ALL: [(Self, &'static str); 9] = [
        (Self::I420, "I420"),
        (Self::I420A, "I420A"),
        (Self::I422, "I422"),
        (Self::I444, "I444"),
        (Self::Nv12, "NV12"),
        (Self::Rgba, "RGBA"),
        (Self::Rgbx, "RGBX"),
        (Self::Bgra, "BGRA"),
        (Self::Bgrx, "BGRX"),
    ];

    fn planes(self) -> &'static [Plane] {
        const FULL: Plane = Plane(1, 1, 1);
        const QUARTER: Plane = Plane(1, 2, 2);
        const HALF: Plane = Plane(1, 2, 1);
        match self {
            Self::I420 => &[FULL, QUARTER, QUARTER],
            Self::I420A => &[FULL, QUARTER, QUARTER, FULL],
            Self::I422 => &[FULL, HALF, HALF],
            Self::I444 => &[FULL, FULL, FULL],
            Self::Nv12 => &[FULL, Plane(2, 2, 2)],
            Self::Rgba | Self::Rgbx | Self::Bgra | Self::Bgrx => &[Plane(4, 1, 1)],
        }
    }

    fn is_rgb(self) -> bool {
        matches!(self, Self::Rgba | Self::Rgbx | Self::Bgra | Self::Bgrx)
    }

    fn is_bgr(self) -> bool {
        matches!(self, Self::Bgra | Self::Bgrx)
    }

    fn opaque(self) -> Self {
        match self {
            Self::I420A => Self::I420,
            Self::Rgba => Self::Rgbx,
            Self::Bgra => Self::Bgrx,
            other => other,
        }
    }

    // planes one after another without gaps, and their bytes in all
    fn tight(self, (width, height): (u32, u32)) -> (Layout, usize) {
        let mut size = 0;
        let layout = self
            .planes()
            .iter()
            .map(|plane| {
                let stride = plane.row_bytes(width as usize);
                let offset = size;
                size += stride * plane.rows(height as usize);
                (offset, stride)
            })
            .collect();
        (layout, size)
    }
}

#[derive(Clone, Copy, Default)]
pub(in crate::script) struct ColorSpace {
    primaries: Option<&'static str>,
    transfer: Option<&'static str>,
    matrix: Option<&'static str>,
    full_range: Option<bool>,
}

impl ColorSpace {
    const SRGB: Self = Self {
        primaries: Some("bt709"),
        transfer: Some("iec61966-2-1"),
        matrix: Some("rgb"),
        full_range: Some(true),
    };
    const BT709: Self = Self {
        primaries: Some("bt709"),
        transfer: Some("bt709"),
        matrix: Some("bt709"),
        full_range: Some(false),
    };

    fn rgb(self, luma: u8, blue: u8, red: u8) -> [u8; 3] {
        let (kr, kb) = match self.matrix {
            Some("bt470bg" | "smpte170m") => (0.299, 0.114),
            Some("bt2020-ncl") => (0.2627, 0.0593),
            _ => (0.2126, 0.0722),
        };
        let kg = 1.0 - kr - kb;
        let (black, luma_span, chroma_span) = if self.full_range == Some(true) {
            (0.0, 255.0, 255.0)
        } else {
            (16.0, 219.0, 224.0)
        };
        let luma = (f32::from(luma) - black) / luma_span;
        let blue = (f32::from(blue) - 128.0) / chroma_span * 2.0 * (1.0 - kb);
        let red = (f32::from(red) - 128.0) / chroma_span * 2.0 * (1.0 - kr);
        [luma + red, luma - (blue * kb + red * kr) / kg, luma + blue]
            .map(|channel| (channel * 255.0).round() as u8)
    }
}

#[derive(Clone, Copy)]
struct Area {
    x: u32,
    y: u32,
    width: u32,
    height: u32,
}

impl Area {
    fn whole((width, height): (u32, u32)) -> Self {
        Self {
            x: 0,
            y: 0,
            width,
            height,
        }
    }

    fn size(self) -> (u32, u32) {
        (self.width, self.height)
    }
}

// the planes are kept without gaps, and the unused byte of an opaque rgb pixel is 255
#[derive(Clone)]
struct Frame {
    format: PixelFormat,
    coded: (u32, u32),
    visible: Area,
    display: (u32, u32),
    color: ColorSpace,
    data: Rc<Vec<u8>>,
}

impl Frame {
    fn rgb(format: PixelFormat, size: (u32, u32), data: Vec<u8>) -> Self {
        Self {
            format,
            coded: size,
            visible: Area::whole(size),
            display: size,
            color: ColorSpace::SRGB,
            data: Rc::new(data),
        }
    }

    fn discard_alpha(&mut self) {
        let format = self.format.opaque();
        if format == self.format {
            return;
        }
        let data = Rc::make_mut(&mut self.data);
        if format.is_rgb() {
            make_opaque(data);
        } else {
            data.truncate(format.tight(self.coded).1);
        }
        self.format = format;
    }

    fn copy(&self, area: Area, layout: &Layout, out: &mut [u8]) {
        let (own, _) = self.format.tight(self.coded);
        let planes = self.format.planes().iter().zip(own).zip(layout);
        for ((plane, (start, stride)), &(offset, spacing)) in planes {
            let left = area.x as usize / plane.1 * plane.0;
            let length = plane.row_bytes(area.width as usize);
            for row in 0..plane.rows(area.height as usize) {
                let from = start + (area.y as usize / plane.2 + row) * stride + left;
                let to = offset + row * spacing;
                out[to..to + length].copy_from_slice(&self.data[from..from + length]);
            }
        }
    }

    fn packed(&self, area: Area, format: PixelFormat) -> Vec<u8> {
        let (layout, size) = self.format.tight(area.size());
        let mut data = vec![0; size];
        self.copy(area, &layout, &mut data);
        if format == self.format {
            return data;
        }
        if self.format.is_rgb() {
            if self.format.is_bgr() != format.is_bgr() {
                data = rgba_to_bgra(&data);
            }
        } else {
            data = self.converted(&data, &layout, area.size(), format);
        }
        if format.opaque() == format {
            make_opaque(&mut data);
        }
        data
    }

    fn converted(
        &self,
        data: &[u8],
        layout: &Layout,
        (width, height): (u32, u32),
        format: PixelFormat,
    ) -> Vec<u8> {
        let chroma = &self.format.planes()[1];
        let mut out = Vec::with_capacity(width as usize * height as usize * 4);
        for y in 0..height as usize {
            for x in 0..width as usize {
                let sample = |plane: usize| {
                    let (offset, stride) = layout[plane];
                    offset + y / chroma.2 * stride + x / chroma.1 * chroma.0
                };
                let blue = sample(1);
                let red = if self.format == PixelFormat::Nv12 {
                    blue + 1
                } else {
                    sample(2)
                };
                let at = y * width as usize + x;
                let mut pixel = self.color.rgb(data[at], data[blue], data[red]);
                if format.is_bgr() {
                    pixel.reverse();
                }
                out.extend(pixel);
                out.push(layout.get(3).map_or(255, |alpha| data[alpha.0 + at]));
            }
        }
        out
    }
}

fn make_opaque(data: &mut [u8]) {
    for pixel in data.as_chunks_mut::<4>().0 {
        pixel[3] = 255;
    }
}

pub(in crate::script) struct VideoFrameState {
    timestamp_us: i64,
    duration_us: Option<u64>,
    // none once the frame is closed
    frame: RefCell<Option<Frame>>,
}

impl VideoFrameState {
    pub(super) fn from_rgba(
        size: (u32, u32),
        data: Vec<u8>,
        timestamp_us: i64,
        duration_us: Option<u64>,
    ) -> Self {
        Self {
            timestamp_us,
            duration_us,
            frame: RefCell::new(Some(Frame::rgb(PixelFormat::Rgba, size, data))),
        }
    }

    // the visible part for an encoder, none once closed
    pub(super) fn host_frame(&self) -> Option<HostVideoFrame> {
        let frame = self.frame.borrow();
        let frame = frame.as_ref()?;
        Some(HostVideoFrame {
            time: self.timestamp_us as f64 / 1_000_000.0,
            width: frame.visible.width,
            height: frame.visible.height,
            bgra: frame.packed(frame.visible, PixelFormat::Bgra),
            surface: None,
        })
    }

    pub(super) fn timing(&self) -> (i64, Option<u64>) {
        (self.timestamp_us, self.duration_us)
    }
}

pub(super) fn create(
    build: &Builder,
    object_prototype: &ObjectHandle,
    globals: &mut Vec<(&'static str, Value)>,
) -> (ObjectHandle, ObjectHandle) {
    use FrameMember as F;
    let video_frame = tagged_proto(object_prototype, "VideoFrame");
    for (name, member) in [
        ("format", F::Format),
        ("codedWidth", F::CodedWidth),
        ("codedHeight", F::CodedHeight),
        ("codedRect", F::CodedRect),
        ("visibleRect", F::VisibleRect),
        ("displayWidth", F::DisplayWidth),
        ("displayHeight", F::DisplayHeight),
        ("duration", F::Duration),
        ("timestamp", F::Timestamp),
        ("colorSpace", F::ColorSpace),
    ] {
        let member = WebCodecsMember::Frame(member);
        add_getter(build, &video_frame, name, member, None);
    }
    for (name, member, length) in [
        ("allocationSize", F::AllocationSize, 0),
        ("clone", F::Clone, 0),
        ("close", F::Close, 0),
        ("copyTo", F::CopyTo, 1),
    ] {
        let member = WebCodecsMember::Frame(member);
        add_method(build, &video_frame, name, member, length);
    }
    let native = wc_native(WebCodecsMember::Frame(F::Constructor));
    let constructor = build.constructor(native, "VideoFrame", 1, &video_frame);
    globals.push(("VideoFrame", Value::Object(constructor)));

    use ColorSpaceMember as C;
    let color_space = tagged_proto(object_prototype, "VideoColorSpace");
    for (name, member) in [
        ("primaries", C::Primaries),
        ("transfer", C::Transfer),
        ("matrix", C::Matrix),
        ("fullRange", C::FullRange),
    ] {
        let member = WebCodecsMember::ColorSpace(member);
        add_getter(build, &color_space, name, member, None);
    }
    let to_json = WebCodecsMember::ColorSpace(C::ToJson);
    add_method(build, &color_space, "toJSON", to_json, 0);
    let native = wc_native(WebCodecsMember::ColorSpace(C::Constructor));
    let constructor = build.constructor(native, "VideoColorSpace", 0, &color_space);
    globals.push(("VideoColorSpace", Value::Object(constructor)));
    (video_frame, color_space)
}

impl ScriptRuntime {
    // a frame's visible pixels with straight alpha and the size it asks to be shown at,
    // an error once it is closed
    pub(in crate::script) fn video_frame_rgba(
        &self,
        value: &Value,
    ) -> Result<Option<FramePicture>, ()> {
        let Some(WebCodecsObject::VideoFrame(state)) = wc_obj(value) else {
            return Ok(None);
        };
        let frame = state.frame.borrow();
        let frame = frame.as_ref().ok_or(())?;
        Ok(Some(FramePicture {
            width: frame.visible.width,
            height: frame.visible.height,
            display: frame.display,
            rgba: frame.packed(frame.visible, PixelFormat::Rgba),
        }))
    }

    fn frame_option(&mut self, options: &Value, name: &str) -> Result<Value, ScriptError> {
        if is_primitive(options) {
            Ok(Value::Undefined)
        } else {
            self.get_property(options, name)
        }
    }

    fn frame_format(&mut self, value: Value) -> Result<PixelFormat, ScriptError> {
        let name = self.coerce_string(value)?;
        PixelFormat::ALL
            .iter()
            .find(|(_, known)| *known == name)
            .map(|&(format, _)| format)
            .ok_or_else(|| {
                self.type_error(format!(
                    "The provided value '{name}' is not a valid enum value of type VideoPixelFormat."
                ))
            })
    }

    fn frame_area(
        &mut self,
        value: &Value,
        coded: (u32, u32),
        format: PixelFormat,
    ) -> Result<Area, ScriptError> {
        if is_primitive(value) {
            return Err(self.type_error("The rect must be a DOMRectInit"));
        }
        let mut sides = [0.0_f64; 4];
        for (side, name) in sides.iter_mut().zip(["x", "y", "width", "height"]) {
            match self.get_property(value, name)? {
                Value::Undefined => {}
                given => *side = self.coerce_number(given)?.trunc(),
            }
        }
        let [x, y, width, height] = sides;
        let inside = x >= 0.0
            && y >= 0.0
            && width >= 1.0
            && height >= 1.0
            && x + width <= f64::from(coded.0)
            && y + height <= f64::from(coded.1);
        if !inside {
            return Err(self.type_error(format!(
                "The rect {x},{y} {width}x{height} is not inside the coded size {}x{}",
                coded.0, coded.1
            )));
        }
        let area = Area {
            x: x as u32,
            y: y as u32,
            width: width as u32,
            height: height as u32,
        };
        if format.planes().iter().any(|plane| {
            !(area.x as usize).is_multiple_of(plane.1) || !(area.y as usize).is_multiple_of(plane.2)
        }) {
            return Err(self.type_error("The rect does not start on a whole chroma sample"));
        }
        Ok(area)
    }

    // the layout given, or one without gaps, and the bytes it reaches
    fn frame_layout(
        &mut self,
        value: Value,
        format: PixelFormat,
        size: (u32, u32),
    ) -> Result<(Layout, usize), ScriptError> {
        if matches!(value, Value::Undefined) {
            return Ok(format.tight(size));
        }
        let given = self.iterate_to_vec(value)?;
        let planes = format.planes();
        if given.len() != planes.len() {
            return Err(self.type_error(format!(
                "The layout has {} planes where the format has {}",
                given.len(),
                planes.len()
            )));
        }
        let mut layout = Layout::new();
        let mut used: Vec<std::ops::Range<usize>> = Vec::new();
        for (given, plane) in given.iter().zip(planes) {
            let mut numbers = [0_usize; 2];
            for (number, name) in numbers.iter_mut().zip(["offset", "stride"]) {
                match self.frame_option(given, name)? {
                    Value::Undefined => {
                        return Err(self.type_error(format!("A plane layout needs its {name}")));
                    }
                    value => *number = self.coerce_uint32(value)? as usize,
                }
            }
            let [offset, stride] = numbers;
            if stride < plane.row_bytes(size.0 as usize) {
                return Err(self.type_error("A plane's stride is shorter than its rows"));
            }
            let span = offset..offset + stride * plane.rows(size.1 as usize);
            if used
                .iter()
                .any(|other| span.start < other.end && other.start < span.end)
            {
                return Err(self.type_error("The planes of the layout overlap"));
            }
            layout.push((offset, stride));
            used.push(span);
        }
        let size = used.iter().map(|span| span.end).max().unwrap_or(0);
        Ok((layout, size))
    }

    fn color_space(&mut self, init: &Value) -> Result<ColorSpace, ScriptError> {
        if matches!(init, Value::Undefined | Value::Null) {
            return Ok(ColorSpace::default());
        }
        if is_primitive(init) {
            return Err(self.type_error("The color space must be an object"));
        }
        let mut names = [None; 3];
        let known: [(&str, &[&'static str]); 3] = [
            (
                "primaries",
                &["bt709", "bt470bg", "smpte170m", "bt2020", "smpte432"],
            ),
            (
                "transfer",
                &["bt709", "smpte170m", "iec61966-2-1", "linear", "pq", "hlg"],
            ),
            (
                "matrix",
                &["rgb", "bt709", "bt470bg", "smpte170m", "bt2020-ncl"],
            ),
        ];
        for (slot, (member, known)) in names.iter_mut().zip(known) {
            let value = self.get_property(init, member)?;
            if matches!(value, Value::Undefined | Value::Null) {
                continue;
            }
            let name = self.coerce_string(value)?;
            *slot = known.iter().copied().find(|known| *known == name);
            if slot.is_none() {
                return Err(self.type_error(format!(
                    "The provided value '{name}' is not a valid {member} of a color space"
                )));
            }
        }
        let full_range = match self.get_property(init, "fullRange")? {
            Value::Undefined | Value::Null => None,
            value => Some(value.truthy()),
        };
        let [primaries, transfer, matrix] = names;
        Ok(ColorSpace {
            primaries,
            transfer,
            matrix,
            full_range,
        })
    }

    pub(super) fn construct_color_space(
        &mut self,
        init: &Value,
        new_target: &Value,
    ) -> Result<Value, ScriptError> {
        let space = self.color_space(init)?;
        self.color_space_object(space, Some(new_target))
    }

    fn color_space_object(
        &mut self,
        space: ColorSpace,
        new_target: Option<&Value>,
    ) -> Result<Value, ScriptError> {
        let prototype = self.intrinsics.webcodecs.video_color_space.clone();
        self.new_wc_object(prototype, WebCodecsObject::ColorSpace(space), new_target)
            .map(Value::Object)
    }

    pub(super) fn call_color_space(
        &mut self,
        member: ColorSpaceMember,
        this: &Value,
    ) -> Result<Value, ScriptError> {
        let Some(WebCodecsObject::ColorSpace(space)) = wc_obj(this) else {
            return Err(self.type_error("Illegal invocation"));
        };
        let text = |name: Option<&'static str>| {
            name.map_or(Value::Null, |name| Value::String(name.into()))
        };
        let full_range = space.full_range.map_or(Value::Null, Value::Bool);
        Ok(match member {
            ColorSpaceMember::Constructor => {
                return Err(self.type_error("WebCodecs constructor requires 'new'"));
            }
            ColorSpaceMember::Primaries => text(space.primaries),
            ColorSpaceMember::Transfer => text(space.transfer),
            ColorSpaceMember::Matrix => text(space.matrix),
            ColorSpaceMember::FullRange => full_range,
            ColorSpaceMember::ToJson => plain_object([
                ("fullRange".to_string(), full_range),
                ("matrix".to_string(), text(space.matrix)),
                ("primaries".to_string(), text(space.primaries)),
                ("transfer".to_string(), text(space.transfer)),
            ]),
        })
    }

    // the picture a canvas, an image, a video or an ImageBitmap shows, none for other values
    fn pictured_frame(
        &mut self,
        source: &Value,
        discard: bool,
    ) -> Result<Option<Frame>, ScriptError> {
        let node = match source {
            Value::Element(handle) => Some(handle.clone()),
            other => Self::offscreen_element(other),
        }
        .map(|handle| handle.id);
        let pictured = match source {
            Value::Element(handle) => {
                let document = self.document.borrow();
                ["canvas", "img", "video"]
                    .iter()
                    .any(|name| is_html(&document, handle.id, name))
            }
            Value::Object(object) => {
                node.is_some() || matches!(object.borrow().class, ObjectClass::ImageBitmap(_))
            }
            _ => false,
        };
        if !pictured {
            return Ok(None);
        }
        let empty = "Failed to construct 'VideoFrame': The image source has no picture.";
        let Ok(pixels) = self.texture_source(source) else {
            return Err(self.throw_value(dom_exception("InvalidStateError", empty)));
        };
        if node.is_some_and(|node| self.taints_canvas(node)) {
            return Err(self.throw_value(dom_exception(
                "SecurityError",
                "Failed to construct 'VideoFrame': The image source holds cross-origin data.",
            )));
        }
        let opaque = node.is_some_and(|node| self.canvas_is_opaque(node));
        let (width, height, mut pixels) = match pixels {
            Some(picture) => picture,
            None => match node.and_then(|node| self.canvas_extent(node)) {
                Some((width, height)) => {
                    let pixels = vec![[0; 4]; width as usize * height as usize];
                    (width, height, pixels)
                }
                None => return Err(self.throw_value(dom_exception("InvalidStateError", empty))),
            },
        };
        for pixel in &mut pixels {
            pixel.swap(0, 2);
            if discard || opaque {
                let alpha = u32::from(pixel[3]);
                *pixel = pixel.map(|channel| ((u32::from(channel) * alpha + 127) / 255) as u8);
                pixel[3] = 255;
            }
        }
        let format = if discard || opaque {
            PixelFormat::Bgrx
        } else {
            PixelFormat::Bgra
        };
        Ok(Some(Frame::rgb(
            format,
            (width, height),
            pixels.into_flattened(),
        )))
    }

    fn buffered_frame(&mut self, source: &Value, init: &Value) -> Result<Frame, ScriptError> {
        let bytes = self.read_buffer_source(source)?;
        let format = self.frame_option(init, "format")?;
        let format = self.frame_format(format)?;
        let mut coded = [0; 2];
        for (side, name) in coded.iter_mut().zip(["codedWidth", "codedHeight"]) {
            let value = self.frame_option(init, name)?;
            *side = self.coerce_uint32(value)?;
            if *side == 0 {
                return Err(self.type_error(format!("{name} must be nonzero")));
            }
        }
        let coded = (coded[0], coded[1]);
        if u64::from(coded.0) * u64::from(coded.1) * 4 > MAX_VIDEO_FRAME_BYTES as u64 {
            return Err(self.range_error("VideoFrame exceeds maximum size"));
        }
        let layout = self.frame_option(init, "layout")?;
        let (layout, needed) = self.frame_layout(layout, format, coded)?;
        if bytes.len() < needed {
            return Err(self.type_error("VideoFrame data buffer is too small"));
        }
        let color = match self.frame_option(init, "colorSpace")? {
            Value::Undefined if format.is_rgb() => ColorSpace::SRGB,
            Value::Undefined => ColorSpace::BT709,
            given => self.color_space(&given)?,
        };
        let (tight, size) = format.tight(coded);
        let mut data = vec![0; size];
        let planes = format.planes().iter().zip(tight).zip(layout);
        for ((plane, (to, length)), (from, stride)) in planes {
            for row in 0..plane.rows(coded.1 as usize) {
                let from = from + row * stride;
                let to = to + row * length;
                data[to..to + length].copy_from_slice(&bytes[from..from + length]);
            }
        }
        if format.is_rgb() && format.opaque() == format {
            make_opaque(&mut data);
        }
        Ok(Frame {
            format,
            color,
            ..Frame::rgb(format, coded, data)
        })
    }

    pub(super) fn construct_video_frame(
        &mut self,
        source: &Value,
        init: &Value,
        new_target: &Value,
    ) -> Result<Value, ScriptError> {
        if is_primitive(init) && !matches!(init, Value::Undefined | Value::Null) {
            return Err(self.type_error("VideoFrame init must be an object"));
        }
        let discard = match self.frame_option(init, "alpha")? {
            Value::Undefined => false,
            value => match self.coerce_string(value)?.as_str() {
                "keep" => false,
                "discard" => true,
                _ => return Err(self.type_error("VideoFrame alpha must be 'keep' or 'discard'")),
            },
        };
        let timestamp = match self.frame_option(init, "timestamp")? {
            Value::Undefined => None,
            value => Some(self.coerce_number(value)? as i64),
        };
        let mut duration_us = match self.frame_option(init, "duration")? {
            Value::Undefined => None,
            value => Some(self.coerce_number(value)? as u64),
        };
        let mut fallback = None;
        let mut frame = if let Some(WebCodecsObject::VideoFrame(state)) = wc_obj(source) {
            let Some(frame) = state.frame.borrow().clone() else {
                return Err(self.throw_value(dom_exception(
                    "InvalidStateError",
                    "Failed to construct 'VideoFrame': The source frame is closed.",
                )));
            };
            fallback = Some(state.timestamp_us);
            duration_us = duration_us.or(state.duration_us);
            frame
        } else {
            let is_video = matches!(source, Value::Element(handle)
                if is_html(&self.document.borrow(), handle.id, "video"));
            if is_video {
                let time = self.get_property(source, "currentTime")?;
                fallback = Some((self.coerce_number(time)? * 1_000_000.0) as i64);
            } else if timestamp.is_none() {
                return Err(
                    self.type_error("Failed to construct 'VideoFrame': timestamp is required.")
                );
            }
            match self.pictured_frame(source, discard)? {
                Some(frame) => frame,
                None => self.buffered_frame(source, init)?,
            }
        };
        if discard {
            frame.discard_alpha();
        }
        let visible = self.frame_option(init, "visibleRect")?;
        if !matches!(visible, Value::Undefined) {
            let area = self.frame_area(&visible, frame.coded, frame.format)?;
            // the pixels keep the shape the source gave them
            let scaled = |shown: u32, seen: u32, now: u32| {
                (f64::from(now) * f64::from(shown) / f64::from(seen)).round() as u32
            };
            frame.display = (
                scaled(frame.display.0, frame.visible.width, area.width).max(1),
                scaled(frame.display.1, frame.visible.height, area.height).max(1),
            );
            frame.visible = area;
        }
        let width = self.frame_option(init, "displayWidth")?;
        let height = self.frame_option(init, "displayHeight")?;
        if !matches!((&width, &height), (Value::Undefined, Value::Undefined)) {
            let sides = (self.coerce_uint32(width)?, self.coerce_uint32(height)?);
            if sides.0 == 0 || sides.1 == 0 {
                return Err(self.type_error("displayWidth and displayHeight must both be nonzero"));
            }
            frame.display = sides;
        }
        let state = VideoFrameState {
            timestamp_us: timestamp.or(fallback).unwrap_or_default(),
            duration_us,
            frame: RefCell::new(Some(frame)),
        };
        self.video_frame_object(state, Some(new_target))
    }

    pub(super) fn video_frame_object(
        &mut self,
        state: VideoFrameState,
        new_target: Option<&Value>,
    ) -> Result<Value, ScriptError> {
        let prototype = self.intrinsics.webcodecs.video_frame.clone();
        let class = WebCodecsObject::VideoFrame(Rc::new(state));
        self.new_wc_object(prototype, class, new_target)
            .map(Value::Object)
    }

    pub(super) fn call_video_frame(
        &mut self,
        member: FrameMember,
        this: &Value,
        arguments: &[Value],
    ) -> Result<Value, ScriptError> {
        use FrameMember as F;
        let Some(WebCodecsObject::VideoFrame(state)) = wc_obj(this) else {
            return Err(self.type_error("Illegal invocation"));
        };
        let argument = |index: usize| arguments.get(index).cloned().unwrap_or(Value::Undefined);
        match member {
            F::Constructor => {
                return Err(self.type_error("WebCodecs constructor requires 'new'"));
            }
            F::Timestamp => return Ok(Value::Number(state.timestamp_us as f64)),
            F::Duration => {
                return Ok(state
                    .duration_us
                    .map_or(Value::Null, |duration| Value::Number(duration as f64)));
            }
            F::Close => {
                state.frame.borrow_mut().take();
                return Ok(Value::Undefined);
            }
            _ => {}
        }
        let frame = state.frame.borrow().clone();
        let side = |side: Option<u32>| Ok(Value::Number(f64::from(side.unwrap_or(0))));
        match member {
            F::CodedWidth => return side(frame.map(|frame| frame.coded.0)),
            F::CodedHeight => return side(frame.map(|frame| frame.coded.1)),
            F::DisplayWidth => return side(frame.map(|frame| frame.display.0)),
            F::DisplayHeight => return side(frame.map(|frame| frame.display.1)),
            F::Format | F::CodedRect | F::VisibleRect if frame.is_none() => return Ok(Value::Null),
            F::ColorSpace => {
                let space = frame.map(|frame| frame.color).unwrap_or_default();
                return self.color_space_object(space, None);
            }
            _ => {}
        }
        let Some(frame) = frame else {
            let closed = dom_exception("InvalidStateError", "The VideoFrame is closed.");
            if matches!(member, F::CopyTo) {
                return Ok(Value::Promise(self.rejected_promise_value(closed)));
            }
            return Err(self.throw_value(closed));
        };
        match member {
            F::Format => Ok(Value::String(
                PixelFormat::ALL[frame.format as usize].1.into(),
            )),
            F::CodedRect | F::VisibleRect => {
                let area = if matches!(member, F::CodedRect) {
                    Area::whole(frame.coded)
                } else {
                    frame.visible
                };
                let sides = [area.x, area.y, area.width, area.height]
                    .map(|side| Value::Number(f64::from(side)));
                self.construct_rect(true, sides.to_vec(), Value::Undefined)
            }
            F::AllocationSize => {
                let (_, _, _, size) = self.frame_copy(&frame, &argument(0))?;
                Ok(Value::Number(size as f64))
            }
            F::CopyTo => Ok(Value::Promise(
                match self.copy_frame(&frame, &argument(0), &argument(1)) {
                    Ok(layout) => self.fulfilled_promise(layout),
                    Err(error) => {
                        let reason = self.take_thrown(error);
                        self.rejected_promise_value(reason)
                    }
                },
            )),
            _ => {
                let copy = VideoFrameState {
                    timestamp_us: state.timestamp_us,
                    duration_us: state.duration_us,
                    frame: RefCell::new(Some(frame)),
                };
                self.video_frame_object(copy, None)
            }
        }
    }

    // the part, format and layout a copy asks for, and the bytes it takes
    fn frame_copy(
        &mut self,
        frame: &Frame,
        options: &Value,
    ) -> Result<(Area, PixelFormat, Layout, usize), ScriptError> {
        let format = match self.frame_option(options, "format")? {
            Value::Undefined => frame.format,
            value => self.frame_format(value)?,
        };
        if format != frame.format && !format.is_rgb() {
            return Err(self.throw_value(dom_exception(
                "NotSupportedError",
                "A VideoFrame is only converted to RGBA, RGBX, BGRA and BGRX.",
            )));
        }
        let area = match self.frame_option(options, "rect")? {
            Value::Undefined => frame.visible,
            value => self.frame_area(&value, frame.coded, frame.format)?,
        };
        let layout = self.frame_option(options, "layout")?;
        let (layout, size) = self.frame_layout(layout, format, area.size())?;
        Ok((area, format, layout, size))
    }

    fn copy_frame(
        &mut self,
        frame: &Frame,
        destination: &Value,
        options: &Value,
    ) -> Result<Value, ScriptError> {
        let (area, format, layout, size) = self.frame_copy(frame, options)?;
        // bytes between the rows stay as they are
        let mut bytes = self.read_buffer_source(destination)?;
        if bytes.len() < size {
            return Err(self.type_error("The destination is too small for the frame"));
        }
        bytes.truncate(size);
        if format == frame.format {
            frame.copy(area, &layout, &mut bytes);
        } else {
            let converted = Frame::rgb(format, area.size(), frame.packed(area, format));
            converted.copy(converted.visible, &layout, &mut bytes);
        }
        self.write_buffer_source(destination, &bytes)?;
        let layout = layout
            .into_iter()
            .map(|(offset, stride)| {
                plain_object([
                    ("offset".to_string(), Value::Number(offset as f64)),
                    ("stride".to_string(), Value::Number(stride as f64)),
                ])
            })
            .collect();
        Ok(Self::new_array(layout))
    }
}
