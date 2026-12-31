// a file on a server, read in pieces while it plays: a thread of its own fetches the piece a
// reader waits for, then the ones after it, and what has come stays for every reader

use std::io::{Error, Read, Result, Seek, SeekFrom};
use std::ops::Range;
use std::sync::{Arc, Condvar, Mutex, MutexGuard, PoisonError};
use std::time::Duration;

use crate::bridge::Waker;
use crate::web_audio::lock;

pub(crate) const PIECE: usize = 512 * 1024;
// pieces fetched past the one read last
const AHEAD: usize = 8;
const TRIES: u32 = 3;
const PAUSE: Duration = Duration::from_millis(250);

pub struct RemoteBody(Arc<Shared>);

struct Shared {
    len: usize,
    state: Mutex<State>,
    changed: Condvar,
}

struct State {
    pieces: Vec<Option<Vec<u8>>>,
    // the pieces readers wait for now, and the one read last
    waited: Vec<usize>,
    last: usize,
    failed: bool,
    closed: bool,
}

impl State {
    fn next(&self) -> Option<usize> {
        let end = self.pieces.len().min(self.last + 1 + AHEAD);
        self.waited
            .iter()
            .copied()
            .chain(self.last..end)
            .find(|&piece| self.pieces[piece].is_none())
    }
}

impl RemoteBody {
    pub fn reader(self: &Arc<Self>) -> impl Read + Seek + Send + use<> {
        RemoteReader {
            body: self.clone(),
            at: 0,
        }
    }

    // first is the file's first piece, and fetch gets any other range of it
    pub(crate) fn open(
        first: Vec<u8>,
        len: usize,
        waker: Option<Waker>,
        fetch: impl Fn(Range<usize>) -> Option<Vec<u8>> + Send + 'static,
    ) -> Option<Self> {
        if first.len() != PIECE || len <= PIECE {
            return None;
        }
        let mut pieces = Vec::new();
        pieces.resize_with(len.div_ceil(PIECE), || None);
        pieces[0] = Some(first);
        let shared = Arc::new(Shared {
            len,
            state: Mutex::new(State {
                pieces,
                waited: Vec::new(),
                last: 0,
                failed: false,
                closed: false,
            }),
            changed: Condvar::new(),
        });
        let loading = shared.clone();
        std::thread::Builder::new()
            .name("ceri-media-load".into())
            .spawn(move || load(&loading, waker.as_ref(), fetch))
            .ok()?;
        Some(Self(shared))
    }

    #[allow(clippy::len_without_is_empty)]
    pub fn len(&self) -> usize {
        self.0.len
    }

    // copies what the file holds from offset on, waiting for it to arrive; fewer bytes than
    // asked for only at the end of the file
    pub fn read_at(&self, offset: usize, into: &mut [u8]) -> Result<usize> {
        let end = self.len().min(offset.saturating_add(into.len()));
        let mut at = offset;
        while at < end {
            let piece = at / PIECE;
            let within = at % PIECE;
            let state = self.wait_for(piece)?;
            let bytes = state.pieces[piece].as_ref().expect("waited for above");
            let count = (end - at).min(bytes.len() - within);
            into[at - offset..][..count].copy_from_slice(&bytes[within..][..count]);
            at += count;
        }
        Ok(end.saturating_sub(offset))
    }

    fn wait_for(&self, piece: usize) -> Result<MutexGuard<'_, State>> {
        let mut state = lock(&self.0.state);
        state.last = piece;
        self.0.changed.notify_all();
        if state.pieces[piece].is_none() {
            state.waited.push(piece);
            while state.pieces[piece].is_none() && !state.failed {
                state = (self.0.changed.wait(state)).unwrap_or_else(PoisonError::into_inner);
            }
            let place = state.waited.iter().position(|&waited| waited == piece);
            state.waited.swap_remove(place.expect("pushed above"));
            if state.pieces[piece].is_none() {
                return Err(Error::other("the server stopped sending the file"));
            }
        }
        Ok(state)
    }

    // the whole file, for a decoder that reads no pieces
    pub fn read_all(&self) -> Result<Vec<u8>> {
        let mut all = vec![0; self.len()];
        self.read_at(0, &mut all)?;
        Ok(all)
    }

    // a reader has nothing to go on with
    pub(crate) fn starves(&self) -> bool {
        !lock(&self.0.state).waited.is_empty()
    }

    pub(crate) fn failed(&self) -> bool {
        lock(&self.0.state).failed
    }

    pub(crate) fn arrived(&self) -> usize {
        lock(&self.0.state).pieces.iter().flatten().count()
    }

    // the stretches of the file that have come, as parts of the whole
    pub(crate) fn loaded(&self) -> Vec<(f64, f64)> {
        let state = lock(&self.0.state);
        let part = |piece: usize| (piece * PIECE).min(self.0.len) as f64 / self.0.len as f64;
        let mut loaded: Vec<(f64, f64)> = Vec::new();
        for piece in (0..state.pieces.len()).filter(|&piece| state.pieces[piece].is_some()) {
            let (start, end) = (part(piece), part(piece + 1));
            match loaded.last_mut().filter(|last| last.1 == start) {
                Some(last) => last.1 = end,
                None => loaded.push((start, end)),
            }
        }
        loaded
    }
}

impl Drop for RemoteBody {
    fn drop(&mut self) {
        lock(&self.0.state).closed = true;
        self.0.changed.notify_all();
    }
}

fn load(
    shared: &Shared,
    waker: Option<&Waker>,
    fetch: impl Fn(Range<usize>) -> Option<Vec<u8>>,
) {
    let mut tries = 0;
    loop {
        let piece = {
            let mut state = lock(&shared.state);
            loop {
                if state.closed || state.pieces.iter().all(Option::is_some) {
                    return;
                }
                if let Some(piece) = state.next() {
                    break piece;
                }
                state = (shared.changed.wait(state)).unwrap_or_else(PoisonError::into_inner);
            }
        };
        let range = piece * PIECE..((piece + 1) * PIECE).min(shared.len);
        let expected = range.len();
        let bytes = fetch(range).filter(|bytes| bytes.len() == expected);
        tries = if bytes.is_some() { 0 } else { tries + 1 };
        let mut state = lock(&shared.state);
        state.failed = tries == TRIES;
        state.pieces[piece] = bytes;
        let failed = state.failed;
        drop(state);
        shared.changed.notify_all();
        if let Some(waker) = waker {
            waker();
        }
        if failed {
            return;
        }
        if tries > 0 {
            std::thread::sleep(PAUSE * tries);
        }
    }
}

struct RemoteReader {
    body: Arc<RemoteBody>,
    at: u64,
}

impl Read for RemoteReader {
    fn read(&mut self, into: &mut [u8]) -> Result<usize> {
        // a piece at a time, so a buffered reader starts on what has already come
        let within = self.at as usize % PIECE;
        let count = into.len().min(PIECE - within);
        let read = self.body.read_at(self.at as usize, &mut into[..count])?;
        self.at += read as u64;
        Ok(read)
    }
}

impl Seek for RemoteReader {
    fn seek(&mut self, to: SeekFrom) -> Result<u64> {
        let (base, offset) = match to {
            SeekFrom::Start(at) => (at, 0),
            SeekFrom::Current(offset) => (self.at, offset),
            SeekFrom::End(offset) => (self.body.len() as u64, offset),
        };
        self.at = base
            .checked_add_signed(offset)
            .ok_or_else(|| Error::other("a seek before the start of the file"))?;
        Ok(self.at)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn file() -> Vec<u8> {
        (0..PIECE * 12 + 77).map(|at| (at / 1000) as u8).collect()
    }

    type Asked = Arc<Mutex<Vec<usize>>>;

    fn served(answer: impl Fn(&[u8], usize) -> Option<Vec<u8>> + Send + 'static) -> (RemoteBody, Asked) {
        let file = file();
        let asked = Asked::default();
        let log = asked.clone();
        let body = RemoteBody::open(file[..PIECE].to_vec(), file.len(), None, move |range| {
            lock(&log).push(range.start / PIECE);
            answer(&file[range.clone()], range.start / PIECE)
        });
        (body.unwrap(), asked)
    }

    #[test]
    fn a_reader_gets_the_piece_it_asks_for_before_the_file_has_come() {
        let file = file();
        let (body, asked) = served(|bytes, _| Some(bytes.to_vec()));
        let mut reader = RemoteReader {
            body: Arc::new(body),
            at: 0,
        };
        reader.seek(SeekFrom::End(-50)).unwrap();
        let mut tail = Vec::new();
        reader.read_to_end(&mut tail).unwrap();
        assert_eq!(tail, file[file.len() - 50..]);
        // the end came although the middle was left for when a reader gets near it
        assert!(!lock(&asked).contains(&10));
        reader.seek(SeekFrom::Start(PIECE as u64 - 3)).unwrap();
        let mut across = [0; 6];
        reader.read_exact(&mut across).unwrap();
        assert_eq!(across, file[PIECE - 3..PIECE + 3]);
        assert_eq!(reader.body.read_all().unwrap(), file);
        assert_eq!(reader.body.loaded(), [(0.0, 1.0)]);
        assert!(!reader.body.starves());
        let mut each = lock(&asked).clone();
        each.sort_unstable();
        assert_eq!(each, (1..13).collect::<Vec<_>>());
    }

    #[test]
    fn a_piece_that_keeps_failing_ends_the_wait_for_it() {
        let once = std::sync::atomic::AtomicBool::new(true);
        let (body, asked) = served(move |bytes, piece| {
            let blip = piece == 1 && once.swap(false, std::sync::atomic::Ordering::Relaxed);
            (piece < 3 && !blip).then(|| bytes.to_vec())
        });
        let mut byte = [0];
        assert_eq!(body.read_at(PIECE, &mut byte).unwrap(), 1);
        assert_eq!(body.read_at(2 * PIECE, &mut byte).unwrap(), 1);
        assert!(body.read_at(3 * PIECE, &mut byte).is_err());
        assert!(body.failed());
        assert_eq!(lock(&asked).iter().filter(|&&piece| piece == 3).count(), 3);
    }
}
