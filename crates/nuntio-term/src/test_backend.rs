//! A backend whose output, hang-ups and exits a test scripts, so the IO
//! loop runs without a shell. Two socket pairs stand in for the PTY's file
//! and alacritty's signal pipe: the data socket is registered with the
//! loop's interest (and parked with it), the event socket always wakes the
//! loop for exits and helper failures.

use std::collections::VecDeque;
use std::io::{self, ErrorKind, Read, Write};
use std::os::unix::net::UnixStream;
use std::process::ExitStatus;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use alacritty_terminal::event::WindowSize;
use polling::{PollMode, Poller};

use crate::backend::{Backend, BackendEvent, Capabilities};
use crate::sync::lock;

/// Largest piece a read returns.
const READ_PIECE: usize = 16 * 1024;
/// Key of the event socket's registration.
const EVENT_KEY: usize = 1;

enum Chunk {
    Data(Vec<u8>),
    /// A read of 0 bytes.
    Eof,
    /// A read failing with EIO: a hang-up only on Linux.
    #[cfg(target_os = "linux")]
    Eio,
}

#[derive(Default)]
struct Inner {
    chunks: VecDeque<Chunk>,
    /// Read again and again once `chunks` is empty.
    endless: Option<Vec<u8>>,
    events: VecDeque<BackendEvent>,
    written: Vec<u8>,
    resizes: Vec<WindowSize>,
    reads: usize,
    /// Registered without interest: the loop parked the backend.
    parked: bool,
}

pub(crate) struct Scripted {
    shared: Arc<Mutex<Inner>>,
    data_rx: UnixStream,
    event_rx: UnixStream,
    caps: Capabilities,
    pid: Option<u32>,
}

/// The test's side of a [`Scripted`] backend.
#[derive(Clone)]
pub(crate) struct Script {
    shared: Arc<Mutex<Inner>>,
    data_tx: Arc<UnixStream>,
    event_tx: Arc<UnixStream>,
}

/// A scripted backend with `caps`, whose process is `pid`, and its script.
pub(crate) fn scripted(caps: Capabilities, pid: Option<u32>) -> (Backend, Script) {
    let (data_tx, data_rx) = UnixStream::pair().expect("socket pair");
    let (event_tx, event_rx) = UnixStream::pair().expect("socket pair");
    for rx in [&data_rx, &event_rx] {
        rx.set_nonblocking(true).expect("non-blocking socket");
    }
    let shared = Arc::new(Mutex::new(Inner::default()));
    let backend = Backend::Scripted(Scripted {
        shared: shared.clone(),
        data_rx,
        event_rx,
        caps,
        pid,
    });
    let script = Script {
        shared,
        data_tx: Arc::new(data_tx),
        event_tx: Arc::new(event_tx),
    };
    (backend, script)
}

/// Read and drop whatever `socket` holds.
fn drain(mut socket: &UnixStream) {
    let mut buf = [0; 64];
    while matches!(socket.read(&mut buf), Ok(n) if n > 0) {}
}

/// Wake the loop through `socket`.
fn wake(mut socket: &UnixStream) {
    socket.write_all(&[1]).expect("wake the loop");
}

impl Script {
    /// Change the script and wake the loop, under the lock, so a read that
    /// drains the wakeups can't miss it.
    fn data(&self, change: impl FnOnce(&mut Inner)) {
        let mut inner = lock(&self.shared);
        change(&mut inner);
        wake(&self.data_tx);
    }

    fn event(&self, event: BackendEvent) {
        let mut inner = lock(&self.shared);
        inner.events.push_back(event);
        wake(&self.event_tx);
    }

    /// Output to read, in pieces of at most `READ_PIECE` bytes.
    pub(crate) fn output(&self, bytes: &[u8]) {
        self.data(|inner| inner.chunks.push_back(Chunk::Data(bytes.to_vec())));
    }

    /// Output that never ends: once the queue is read, `chunk` again and
    /// again.
    pub(crate) fn endless(&self, chunk: Vec<u8>) {
        self.data(|inner| inner.endless = Some(chunk));
    }

    /// The next read returns 0 bytes.
    pub(crate) fn eof(&self) {
        self.data(|inner| inner.chunks.push_back(Chunk::Eof));
    }

    /// The next read fails with EIO.
    #[cfg(target_os = "linux")]
    pub(crate) fn eio(&self) {
        self.data(|inner| inner.chunks.push_back(Chunk::Eio));
    }

    pub(crate) fn exit(&self, status: Option<ExitStatus>) {
        self.event(BackendEvent::Exited(status));
    }

    pub(crate) fn helper_failed(&self) {
        self.event(BackendEvent::HelperFailed(None));
    }

    /// What the loop wrote to the program.
    pub(crate) fn written(&self) -> Vec<u8> {
        lock(&self.shared).written.clone()
    }

    /// The sizes the loop applied.
    pub(crate) fn resizes(&self) -> Vec<WindowSize> {
        lock(&self.shared).resizes.clone()
    }

    /// Reads so far, including those that found nothing.
    pub(crate) fn reads(&self) -> usize {
        lock(&self.shared).reads
    }

    /// The loop took the backend out of its interest (hang-up).
    pub(crate) fn parked(&self) -> bool {
        lock(&self.shared).parked
    }

    /// Wait until `done` holds, at most 5 s.
    pub(crate) fn wait_until(&self, done: impl Fn(&Script) -> bool) -> bool {
        let deadline = Instant::now() + Duration::from_secs(5);
        while !done(self) {
            if Instant::now() >= deadline {
                return false;
            }
            std::thread::sleep(Duration::from_millis(5));
        }
        true
    }
}

impl Scripted {
    pub(crate) fn capabilities(&self) -> Capabilities {
        self.caps
    }

    pub(crate) fn pid(&self) -> Option<u32> {
        self.pid
    }

    /// # Safety
    ///
    /// The backend must be deregistered before it is dropped.
    pub(crate) unsafe fn register(
        &mut self,
        poller: &Arc<Poller>,
        interest: polling::Event,
        mode: PollMode,
    ) -> io::Result<()> {
        // SAFETY: forwarded from the caller; both sockets live in `self`.
        unsafe {
            poller.add_with_mode(&self.data_rx, interest, mode)?;
            poller.add_with_mode(
                &self.event_rx,
                polling::Event::readable(EVENT_KEY),
                PollMode::Level,
            )?;
        }
        self.track(interest);
        Ok(())
    }

    pub(crate) fn reregister(
        &mut self,
        poller: &Arc<Poller>,
        interest: polling::Event,
        mode: PollMode,
    ) -> io::Result<()> {
        poller.modify_with_mode(&self.data_rx, interest, mode)?;
        poller.modify_with_mode(
            &self.event_rx,
            polling::Event::readable(EVENT_KEY),
            PollMode::Level,
        )?;
        self.track(interest);
        Ok(())
    }

    pub(crate) fn deregister(&mut self, poller: &Arc<Poller>) -> io::Result<()> {
        poller.delete(&self.data_rx)?;
        poller.delete(&self.event_rx)
    }

    fn track(&self, interest: polling::Event) {
        lock(&self.shared).parked = !interest.readable && !interest.writable;
    }

    pub(crate) fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        let mut inner = lock(&self.shared);
        inner.reads += 1;
        let piece = |data: &[u8], buf: &mut [u8]| {
            let n = data.len().min(buf.len()).min(READ_PIECE);
            buf[..n].copy_from_slice(&data[..n]);
            n
        };
        match inner.chunks.pop_front() {
            Some(Chunk::Data(mut data)) => {
                let n = piece(&data, buf);
                if n < data.len() {
                    data.drain(..n);
                    inner.chunks.push_front(Chunk::Data(data));
                }
                Ok(n)
            }
            Some(Chunk::Eof) => Ok(0),
            #[cfg(target_os = "linux")]
            Some(Chunk::Eio) => Err(io::Error::from_raw_os_error(libc::EIO)),
            None => match &inner.endless {
                Some(chunk) => Ok(piece(chunk, buf)),
                None => {
                    // Nothing left: no more readiness until the script adds some.
                    drain(&self.data_rx);
                    Err(ErrorKind::WouldBlock.into())
                }
            },
        }
    }

    pub(crate) fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        lock(&self.shared).written.extend_from_slice(buf);
        Ok(buf.len())
    }

    pub(crate) fn next_event(&mut self) -> Option<BackendEvent> {
        let mut inner = lock(&self.shared);
        let event = inner.events.pop_front();
        if inner.events.is_empty() {
            drain(&self.event_rx);
        }
        event
    }

    pub(crate) fn resize(&mut self, size: WindowSize) {
        lock(&self.shared).resizes.push(size);
    }
}
