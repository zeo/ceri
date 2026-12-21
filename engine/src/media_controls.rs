use crate::layout::Rect;

#[derive(Clone, Copy)]
pub(crate) struct Press {
    pub node: crate::dom::NodeId,
    pub part: Part,
    pub offset: f32,
    pub last_x: f32,
    pub released: bool,
}

#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub(crate) struct Display {
    pub playing: bool,
    pub volume: f32,
    pub elapsed: u32,
    pub duration: u32,
    pub progress: f32,
    pub video: bool,
    pub visible: bool,
    pub enabled: bool,
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub(crate) struct Rail {
    pub start: f32,
    pub end: f32,
}

impl Rail {
    pub fn fraction(self, x: f32) -> f64 {
        f64::from(((x - self.start) / (self.end - self.start)).clamp(0.0, 1.0))
    }
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub(crate) enum Part {
    Play,
    Seek(Rail),
    Mute,
    Volume(Rail),
    Background,
}

#[derive(Clone, Copy)]
pub(crate) enum Action {
    TogglePlay,
    ToggleMute,
    Seek(f64),
    Volume(f64),
}

impl Part {
    pub fn action(self, x: f32) -> Option<Action> {
        Some(match self {
            Self::Play => Action::TogglePlay,
            Self::Mute => Action::ToggleMute,
            Self::Seek(rail) => Action::Seek(rail.fraction(x)),
            Self::Volume(rail) => Action::Volume(rail.fraction(x)),
            Self::Background => return None,
        })
    }

    pub fn is_slider(self) -> bool {
        matches!(self, Self::Seek(_) | Self::Volume(_))
    }
}

pub(crate) struct Bar {
    pub rect: Rect,
    pub play: f32,
    pub time: Option<f32>,
    pub seek: Option<Rail>,
    pub mute: Option<f32>,
    pub volume: Option<Rail>,
}

impl Bar {
    pub fn new(bounds: Rect, video: bool) -> Self {
        let inset = if video && bounds.width >= 180.0 && bounds.height >= 72.0 {
            8.0
        } else {
            0.0
        };
        let height = (bounds.height - inset).min(if video { 42.0 } else { 54.0 });
        let rect = Rect {
            x: bounds.x + inset,
            y: bounds.y
                + if video {
                    bounds.height - height - inset
                } else {
                    (bounds.height - height) / 2.0
                },
            width: bounds.width - inset * 2.0,
            height,
        };
        let right = rect.x + rect.width;
        let play = rect.x + 26.0f32.min(rect.width / 2.0);
        let volume = (rect.width >= 240.0).then_some(Rail {
            start: right - 80.0,
            end: right - 20.0,
        });
        let mute =
            (rect.width >= 84.0).then_some(right - if volume.is_some() { 108.0 } else { 26.0 });
        let time = (rect.width >= 384.0).then_some(rect.x + 48.0);
        let start = rect.x + if time.is_some() { 161.0 } else { 55.0 };
        let end = mute.unwrap_or(right) - 27.0;
        let seek = (end - start >= 32.0).then_some(Rail { start, end });
        Self {
            rect,
            play,
            time,
            seek,
            mute,
            volume,
        }
    }

    pub fn hit(&self, x: f32, y: f32, video: bool) -> Part {
        let r = self.rect;
        if x < r.x || x > r.x + r.width || y < r.y || y > r.y + r.height {
            return if video { Part::Play } else { Part::Background };
        }
        if (x - self.play).abs() <= 20.0 {
            return Part::Play;
        }
        if let Some(mute) = self.mute
            && (x - mute).abs() <= 18.0
        {
            return Part::Mute;
        }
        if let Some(rail) = self.seek
            && (rail.start - 8.0..=rail.end + 8.0).contains(&x)
        {
            return Part::Seek(rail);
        }
        if let Some(rail) = self.volume
            && (rail.start - 8.0..=rail.end + 8.0).contains(&x)
        {
            return Part::Volume(rail);
        }
        Part::Background
    }
}
