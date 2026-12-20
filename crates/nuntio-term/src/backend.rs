//! What a pane's IO thread reads from and writes to: a pseudoterminal, or
//! on Windows the pipes to nuntio-wsl in WSL.

use std::io::{self, Read, Write};
use std::process::ExitStatus;
use std::sync::Arc;

use alacritty_terminal::event::{OnResize, WindowSize};
use alacritty_terminal::tty::{self, ChildEvent, EventedPty, EventedReadWrite};
use polling::{PollMode, Poller};

#[cfg(all(test, unix))]
use crate::test_backend::Scripted;
#[cfg(windows)]
use crate::wsl_pipe::WslPipe;

pub(crate) enum Backend {
    Pty(tty::Pty),
    #[cfg(windows)]
    Wsl(WslPipe),
    /// Output and events a test scripts.
    #[cfg(all(test, unix))]
    Scripted(Scripted),
}

pub(crate) enum BackendEvent {
    /// The shell exited.
    Exited(Option<ExitStatus>),
    /// nuntio-wsl exited before it started the shell.
    #[cfg_attr(
        not(any(windows, test)),
        expect(dead_code, reason = "only the WSL helper and test backends fail")
    )]
    HelperFailed(Option<ExitStatus>),
}

/// What the IO loop has to know about a backend's stream.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct Capabilities {
    /// ConPTY parses and rewrites the stream: no paste events (5522), no
    /// image protocol for programs.
    pub rewrites_stream: bool,
    /// A read of 0 bytes means the other side hung up (Unix PTY; on macOS
    /// the master reads 0 once the slave hung up).
    pub eof_is_hangup: bool,
}

impl Capabilities {
    /// A pseudoterminal: the Unix PTY, or ConPTY on Windows.
    pub(crate) const PTY: Self = Self {
        rewrites_stream: cfg!(windows),
        eof_is_hangup: cfg!(unix),
    };
    /// nuntio-wsl's pipes: the stream byte for byte.
    pub(crate) const WSL: Self = Self {
        rewrites_stream: false,
        eof_is_hangup: false,
    };
}

/// Starts the backend a pane falls back to when its helper fails, at the
/// given size.
pub(crate) type Fallback = Box<dyn FnOnce(WindowSize) -> io::Result<Backend> + Send>;

impl Backend {
    pub(crate) fn capabilities(&self) -> Capabilities {
        match self {
            Self::Pty(_) => Capabilities::PTY,
            #[cfg(windows)]
            Self::Wsl(_) => Capabilities::WSL,
            #[cfg(all(test, unix))]
            Self::Scripted(scripted) => scripted.capabilities(),
        }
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
        match self {
            // SAFETY: forwarded from the caller.
            Self::Pty(pty) => unsafe { pty.register(poller, interest, mode) },
            #[cfg(windows)]
            Self::Wsl(pipe) => {
                pipe.register(poller, interest);
                Ok(())
            }
            // SAFETY: forwarded from the caller.
            #[cfg(all(test, unix))]
            Self::Scripted(scripted) => unsafe { scripted.register(poller, interest, mode) },
        }
    }

    pub(crate) fn reregister(
        &mut self,
        poller: &Arc<Poller>,
        interest: polling::Event,
        mode: PollMode,
    ) -> io::Result<()> {
        match self {
            Self::Pty(pty) => pty.reregister(poller, interest, mode),
            #[cfg(windows)]
            Self::Wsl(pipe) => {
                pipe.register(poller, interest);
                Ok(())
            }
            #[cfg(all(test, unix))]
            Self::Scripted(scripted) => scripted.reregister(poller, interest, mode),
        }
    }

    pub(crate) fn deregister(&mut self, poller: &Arc<Poller>) -> io::Result<()> {
        match self {
            Self::Pty(pty) => pty.deregister(poller),
            #[cfg(windows)]
            Self::Wsl(pipe) => {
                pipe.deregister();
                Ok(())
            }
            #[cfg(all(test, unix))]
            Self::Scripted(scripted) => scripted.deregister(poller),
        }
    }

    pub(crate) fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        match self {
            Self::Pty(pty) => pty.reader().read(buf),
            #[cfg(windows)]
            Self::Wsl(pipe) => pipe.read(buf),
            #[cfg(all(test, unix))]
            Self::Scripted(scripted) => scripted.read(buf),
        }
    }

    pub(crate) fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        match self {
            Self::Pty(pty) => pty.writer().write(buf),
            #[cfg(windows)]
            Self::Wsl(pipe) => pipe.write(buf),
            #[cfg(all(test, unix))]
            Self::Scripted(scripted) => scripted.write(buf),
        }
    }

    /// Bytes handed to the backend that haven't reached the program's side
    /// yet and keep piling up while the program doesn't read: only the
    /// WSL pipe queues them (a PTY blocks instead).
    pub(crate) fn queued_bytes(&self) -> usize {
        match self {
            Self::Pty(_) => 0,
            #[cfg(windows)]
            Self::Wsl(pipe) => pipe.queued_bytes(),
            #[cfg(all(test, unix))]
            Self::Scripted(_) => 0,
        }
    }

    /// Doesn't block.
    pub(crate) fn next_event(&mut self) -> Option<BackendEvent> {
        match self {
            Self::Pty(pty) => match pty.next_child_event()? {
                ChildEvent::Exited(status) => Some(BackendEvent::Exited(status)),
            },
            #[cfg(windows)]
            Self::Wsl(pipe) => pipe.next_event(),
            #[cfg(all(test, unix))]
            Self::Scripted(scripted) => scripted.next_event(),
        }
    }

    pub(crate) fn resize(&mut self, size: WindowSize) {
        match self {
            Self::Pty(pty) => pty.on_resize(size),
            #[cfg(windows)]
            Self::Wsl(pipe) => pipe.resize(size),
            #[cfg(all(test, unix))]
            Self::Scripted(scripted) => scripted.resize(size),
        }
    }

    /// The process nuntio started: the shell, `login`, or `wsl.exe`.
    pub(crate) fn pid(&self) -> Option<u32> {
        match self {
            #[cfg(unix)]
            Self::Pty(pty) => Some(pty.child().id()),
            #[cfg(windows)]
            Self::Pty(pty) => pty.child_watcher().pid().map(|pid| pid.get()),
            #[cfg(windows)]
            Self::Wsl(pipe) => Some(pipe.pid()),
            #[cfg(all(test, unix))]
            Self::Scripted(scripted) => scripted.pid(),
        }
    }
}
