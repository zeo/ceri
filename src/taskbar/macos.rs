use super::{Progress, WindowControl, badge_text, fraction, window_missing};
use crate::objc::{Id, Point, Rect, Size, application, class, later_on_main, msg, string};

const BAR_HEIGHT: f64 = 16.0;
const INFORMATIONAL: usize = 10;

pub(crate) struct Taskbar;

impl Taskbar {
    pub(crate) fn new(_identifier: &str) -> Self {
        Self
    }

    // the dock shows one progress for the whole app, and an error bounces its icon once
    pub(crate) fn set_progress(
        &self,
        control: &WindowControl,
        window: &str,
        progress: Progress,
    ) -> Result<(), String> {
        control
            .state(window)
            .ok_or_else(|| window_missing(window))?;
        // SAFETY: the dock tile and its views are made and changed on the main thread
        later_on_main(move || unsafe {
            let tile = msg!(application(), c"dockTile"; Id);
            let content = match progress {
                Progress::None => std::ptr::null_mut(),
                Progress::Indeterminate => icon_with_bar(tile, None),
                Progress::Normal(done) | Progress::Paused(done) | Progress::Error(done) => {
                    icon_with_bar(tile, Some(fraction(done)))
                }
            };
            msg!(tile, c"setContentView:", content => Id; ());
            msg!(tile, c"display"; ());
            if matches!(progress, Progress::Error(_)) {
                msg!(application(), c"requestUserAttention:", INFORMATIONAL => usize; isize);
            }
        });
        Ok(())
    }

    pub(crate) fn set_badge_count(
        &self,
        _control: &WindowControl,
        count: Option<u64>,
    ) -> Result<(), String> {
        // SAFETY: the dock tile is changed on the main thread
        later_on_main(move || unsafe {
            let label = count.map_or(std::ptr::null_mut(), |count| string(&badge_text(count)));
            msg!(msg!(application(), c"dockTile"; Id), c"setBadgeLabel:", label => Id; ());
        });
        Ok(())
    }
}

// the app icon with a bar along its foot, full and faint when there is no fraction to show
// SAFETY: runs on the main thread with a live dock tile
unsafe fn icon_with_bar(tile: Id, done: Option<f64>) -> Id {
    // SAFETY: as the caller's
    unsafe {
        let icon = msg!(application(), c"applicationIconImage"; Id);
        let view = msg!(class(c"NSImageView"), c"imageViewWithImage:", icon => Id; Id);
        let width = msg!(tile, c"size"; Size).width;
        let frame = Rect {
            origin: Point::default(),
            size: Size {
                width,
                height: BAR_HEIGHT,
            },
        };
        let bar = msg!(class(c"NSProgressIndicator"), c"alloc"; Id);
        let bar = msg!(bar, c"initWithFrame:", frame => Rect; Id);
        let bar = msg!(bar, c"autorelease"; Id);
        msg!(bar, c"setIndeterminate:", 0 => i8; ());
        msg!(bar, c"setMaxValue:", 1.0 => f64; ());
        msg!(bar, c"setDoubleValue:", done.unwrap_or(1.0) => f64; ());
        if done.is_none() {
            msg!(bar, c"setAlphaValue:", 0.5 => f64; ());
        }
        msg!(view, c"addSubview:", bar => Id; ());
        view
    }
}
