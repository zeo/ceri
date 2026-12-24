// what a page plays, in windows' media overlay and on the lock screen, with the media keys
use ceri_engine::{MediaCommand, MediaControls, MediaPanel, MediaReport, MediaStatus};
use std::cell::RefCell;
use std::sync::Arc;
use std::sync::mpsc::{Sender, channel};
use windows::Foundation::{TimeSpan, TypedEventHandler};
use windows::Media::Playback::MediaPlayer;
use windows::Media::{
    MediaPlaybackStatus, MediaPlaybackType, SystemMediaTransportControls,
    SystemMediaTransportControlsButton as Button, SystemMediaTransportControlsTimelineProperties,
};
use windows::Storage::Streams::{
    DataWriter, InMemoryRandomAccessStream, RandomAccessStreamReference,
};
use windows::core::{HSTRING, Result};

pub struct DesktopMediaControls;

impl MediaControls for DesktopMediaControls {
    // windows takes about a tenth of a second to open them, so a thread of their own does it
    fn open(&self, report: MediaReport) -> std::result::Result<Box<dyn MediaPanel>, String> {
        let (sender, statuses) = channel::<MediaStatus>();
        std::thread::Builder::new()
            .name("media controls".to_string())
            .spawn(move || {
                if let Err(error) = Panel::open(report)
                    .and_then(|panel| statuses.iter().try_for_each(|status| panel.show(&status)))
                {
                    eprintln!("ceri: the media controls stopped: {error}");
                }
            })
            .map_err(|error| error.to_string())?;
        Ok(Box::new(Statuses(sender)))
    }
}

struct Statuses(Sender<MediaStatus>);

impl MediaPanel for Statuses {
    fn show(&self, status: &MediaStatus) {
        // the thread is gone only after an error it has reported
        let _ = self.0.send(status.clone());
    }
}

struct Panel {
    // plays nothing; it is what has controls without a window to ask for them
    player: MediaPlayer,
    controls: SystemMediaTransportControls,
    artwork: RefCell<Option<Arc<[u8]>>>,
}

impl Panel {
    fn open(report: MediaReport) -> Result<Self> {
        let player = MediaPlayer::new()?;
        player.CommandManager()?.SetIsEnabled(false)?;
        let panel = Self {
            controls: player.SystemMediaTransportControls()?,
            player,
            artwork: RefCell::new(None),
        };
        let controls = &panel.controls;
        let pressed = report.clone();
        controls.ButtonPressed(&TypedEventHandler::new(
            move |_,
                  event: windows::core::Ref<
                windows::Media::SystemMediaTransportControlsButtonPressedEventArgs,
            >| {
                let command = match event.ok()?.Button()? {
                    Button::Play => MediaCommand::Play,
                    Button::Pause => MediaCommand::Pause,
                    Button::Stop => MediaCommand::Stop,
                    Button::Next => MediaCommand::Next,
                    Button::Previous => MediaCommand::Previous,
                    Button::Rewind => MediaCommand::SeekBackward,
                    Button::FastForward => MediaCommand::SeekForward,
                    _ => return Ok(()),
                };
                pressed(command);
                Ok(())
            },
        ))?;
        controls.PlaybackPositionChangeRequested(&TypedEventHandler::new(
            move |_,
                  event: windows::core::Ref<
                windows::Media::PlaybackPositionChangeRequestedEventArgs,
            >| {
                let position = event.ok()?.RequestedPlaybackPosition()?;
                report(MediaCommand::SeekTo(position.Duration as f64 / 1e7));
                Ok(())
            },
        ))?;
        controls.SetIsPlayEnabled(true)?;
        controls.SetIsPauseEnabled(true)?;
        controls.SetIsStopEnabled(true)?;
        controls.SetIsRewindEnabled(true)?;
        controls.SetIsFastForwardEnabled(true)?;
        controls.SetIsEnabled(true)?;
        Ok(panel)
    }

    fn show(&self, status: &MediaStatus) -> Result<()> {
        let controls = &self.controls;
        controls.SetIsNextEnabled(status.next)?;
        controls.SetIsPreviousEnabled(status.previous)?;
        controls.SetPlaybackStatus(match status.playing {
            true => MediaPlaybackStatus::Playing,
            false => MediaPlaybackStatus::Paused,
        })?;
        controls.SetPlaybackRate(status.rate)?;

        let display = controls.DisplayUpdater()?;
        display.SetType(MediaPlaybackType::Music)?;
        let music = display.MusicProperties()?;
        music.SetTitle(&HSTRING::from(&status.title))?;
        music.SetArtist(&HSTRING::from(&status.artist))?;
        music.SetAlbumTitle(&HSTRING::from(&status.album))?;
        if *self.artwork.borrow() != status.artwork {
            let picture = status.artwork.as_deref().map(picture).transpose()?;
            display.SetThumbnail(picture.as_ref())?;
            self.artwork.replace(status.artwork.clone());
        }
        display.Update()?;

        let timeline = SystemMediaTransportControlsTimelineProperties::new()?;
        // a live stream has no end to show, which an empty timeline says
        if status.duration.is_finite() {
            timeline.SetEndTime(span(status.duration))?;
            timeline.SetMaxSeekTime(span(status.duration))?;
            timeline.SetPosition(span(status.position))?;
        }
        controls.UpdateTimelineProperties(&timeline)
    }
}

impl Drop for Panel {
    fn drop(&mut self) {
        let _ = self.controls.SetIsEnabled(false);
        let _ = self.player.Close();
    }
}

fn span(seconds: f64) -> TimeSpan {
    TimeSpan {
        Duration: (seconds * 1e7) as i64,
    }
}

fn picture(png: &[u8]) -> Result<RandomAccessStreamReference> {
    let stream = InMemoryRandomAccessStream::new()?;
    let writer = DataWriter::CreateDataWriter(&stream)?;
    writer.WriteBytes(png)?;
    writer.StoreAsync()?.join()?;
    writer.DetachStream()?;
    stream.Seek(0)?;
    RandomAccessStreamReference::CreateFromStream(&stream)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_page_shows_in_the_media_controls() {
        let panel = Panel::open(Arc::new(|_| {})).expect("the controls open");
        let status = MediaStatus {
            title: "Song".into(),
            artist: "Band".into(),
            album: String::new(),
            artwork: Some(Arc::from(&include_bytes!("../docs/banner.png")[..])),
            playing: true,
            duration: 200.0,
            position: 20.0,
            rate: 1.0,
            next: true,
            previous: false,
        };
        panel.show(&status).expect("the controls update");
        let display = panel.controls.DisplayUpdater().unwrap();
        let title = display.MusicProperties().unwrap().Title().unwrap();
        assert_eq!(title, "Song");
        assert!(display.Thumbnail().is_ok());
        assert!(panel.controls.IsNextEnabled().unwrap());
        assert!(!panel.controls.IsPreviousEnabled().unwrap());
    }
}
