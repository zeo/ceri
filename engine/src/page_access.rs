// what a page gets only with the user's leave: the host asks the user, keeps the answers and
// checks them again wherever it hands something out

use crate::bridge::Waker;

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum PageFeature {
    Microphone,
    Camera,
    Location,
    Notifications,
}

impl PageFeature {
    pub const ALL: [Self; 4] = [
        Self::Microphone,
        Self::Camera,
        Self::Location,
        Self::Notifications,
    ];

    // its name in navigator.permissions, in the Permissions-Policy header and in allow
    pub fn name(self) -> &'static str {
        match self {
            Self::Microphone => "microphone",
            Self::Camera => "camera",
            Self::Location => "geolocation",
            Self::Notifications => "notifications",
        }
    }

    pub fn from_name(name: &str) -> Option<Self> {
        Self::ALL.into_iter().find(|feature| feature.name() == name)
    }
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum Standing {
    Granted,
    Denied,
    // the user has yet to be asked
    #[default]
    Prompt,
}

#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct PagePosition {
    pub latitude: f64,
    pub longitude: f64,
    // in metres, as the altitudes are
    pub accuracy: f64,
    pub altitude: Option<f64>,
    pub altitude_accuracy: Option<f64>,
    // degrees clockwise from north
    pub heading: Option<f64>,
    // metres a second
    pub speed: Option<f64>,
    // milliseconds since 1970
    pub time: f64,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PositionError {
    Denied,
    Unavailable,
}

// may be called from any thread, as often as the position changes
pub type PositionReport = Box<dyn Fn(Result<PagePosition, PositionError>) + Send + Sync>;

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct PageNotice {
    pub title: String,
    pub body: String,
    pub lang: String,
    // a newer notice of the site with the same tag takes its place
    pub tag: String,
    // width, height and rows of RGBA pixels
    pub icon: Option<(u32, u32, Vec<u8>)>,
    pub silent: bool,
    // stays until the user does something about it
    pub stays: bool,
    // makes itself heard again where it takes another's place
    pub renotify: bool,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum NoticeEvent {
    Shown,
    Clicked,
    Closed,
    Failed,
}

// may be called from any thread
pub type NoticeReport = Box<dyn Fn(NoticeEvent) + Send + Sync>;

pub trait OpenNotice {
    fn close(&self);
}

// a page in a frame is asked for in the name of the outermost one, whose origin these are given
pub trait PageAccess: Send + Sync {
    fn standing(&self, feature: PageFeature, origin: &str) -> Standing;

    // goes up whenever a standing may have changed
    fn revision(&self) -> u64;

    // the waker is for when the revision goes up
    fn watch(&self, waker: Waker);

    // called on a thread of its own, which waits for the user
    fn ask(&self, features: &[PageFeature], origin: &str) -> bool;

    // reports positions until what this returns is dropped
    fn locate(
        &self,
        precise: bool,
        origin: &str,
        report: PositionReport,
    ) -> Box<dyn std::any::Any>;

    // the notice stays when what this returns is dropped
    fn notify(
        &self,
        notice: PageNotice,
        origin: &str,
        report: NoticeReport,
    ) -> Box<dyn OpenNotice>;
}
