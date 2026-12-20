//! What becomes of a pane's output: the working directory it reports, the
//! inline images, Kitty graphics, cell size and clipboard requests taken out
//! of the stream, and the rest parsed into the grid, all in stream order and
//! with replies in the order of their queries. A read pass holds the term
//! lock at most for `MAX_LOCKED_READ` bytes and gives it up while an image
//! decodes, so the main thread can draw.

use std::sync::atomic::AtomicU32;
use std::sync::{Arc, Mutex};
use std::time::Instant;

use alacritty_terminal::event::{Event, EventListener};
use alacritty_terminal::sync::FairMutex;
use alacritty_terminal::term::{Term, TermMode};
use alacritty_terminal::vte::ansi::Processor;
use parking_lot::MutexGuard;

use crate::clipboard::{self, PasteEvents};
use crate::image::{self, CellGeometry, ImageKey, ImageStore, TermImage};
use crate::image_scan::{GraphicsRequest, ImageRequest, ImageScanner, ScanEvent};
use crate::kitty::{self, Accepted, Transfers};
use crate::osc_cwd::{CwdScanner, ReportedDir};
use crate::pane::{Listener, Remote, foreground_group};
use crate::sync::lock;

/// Bytes parsed per read pass before the term lock is given up again, so
/// the main thread can draw during floods of output.
pub(crate) const MAX_LOCKED_READ: usize = u16::MAX as usize;
/// The escape that begins a synchronized update (DEC 2026).
const BSU: &[u8] = b"\x1b[?2026h";

/// What the IO loop keeps doing while a pass waits for an image.
pub(crate) trait Serve {
    /// Take pending messages and write what the backend accepts, without
    /// blocking.
    fn service(&mut self);
    /// Run `work` on a worker while serving messages; None if the worker
    /// panicked.
    fn work_serving<R: Send>(&mut self, work: impl FnOnce() -> R + Send) -> Option<R>;
    /// The pane is closing: the pass stops.
    fn shutdown_requested(&self) -> bool;
}

/// What the stream reports to and shares with the pane.
pub(crate) struct StreamParts {
    pub listener: Listener,
    pub images: Arc<Mutex<ImageStore>>,
    pub reported_dir: Arc<Mutex<Option<ReportedDir>>>,
    /// The pid of the process behind the backend, for the foreground group.
    pub child_pid: Arc<AtomicU32>,
    /// What nuntio-wsl reports about a WSL pane.
    pub remote: Arc<Mutex<Remote>>,
}

/// The scanners and the parser a pane's output goes through.
pub(crate) struct OutputStream {
    parts: StreamParts,
    parser: Processor,
    scanner: ImageScanner,
    cwd: CwdScanner,
    /// Chunks of a Kitty graphics transfer received so far.
    kitty: Transfers,
}

/// How a pass goes on after a piece of output.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Flow {
    /// Read on.
    More,
    /// `MAX_LOCKED_READ` bytes were parsed: give up the lock, output may be
    /// left.
    Capped,
    /// The pane is closing.
    Shutdown,
}

impl OutputStream {
    pub(crate) fn new(parts: StreamParts) -> Self {
        Self {
            parts,
            parser: Processor::new(),
            scanner: ImageScanner::default(),
            cwd: CwdScanner::default(),
            kitty: Transfers::default(),
        }
    }

    /// When an open synchronized update (DEC 2026) times out.
    pub(crate) fn sync_deadline(&self) -> Option<Instant> {
        self.parser.sync_timeout().sync_timeout()
    }

    /// Apply a synchronized update that timed out, and wake the main thread.
    pub(crate) fn flush_expired_sync(&mut self, term: &FairMutex<Term<Listener>>) {
        if self.sync_deadline().is_some_and(|t| t <= Instant::now()) {
            self.parser.stop_sync(&mut *term.lock());
            self.parts.listener.send_event(Event::Wakeup);
        }
    }

    /// Begin a read pass: reserves the next term lock. `paste_events`: the
    /// backend passes the stream unchanged, so programs may use paste
    /// events.
    pub(crate) fn begin<'a>(
        &'a mut self,
        term: &'a FairMutex<Term<Listener>>,
        paste_events: bool,
    ) -> Pass<'a> {
        Pass {
            lease: Some(term.lease()),
            guard: None,
            stream: self,
            term,
            processed: 0,
            applied: false,
            outside_text: false,
            paste_events,
        }
    }
}

/// One read pass: output fed until the backend has no more, the pass is
/// capped or the pane closes.
pub(crate) struct Pass<'a> {
    stream: &'a mut OutputStream,
    term: &'a FairMutex<Term<Listener>>,
    /// Dropped before `lease`.
    guard: Option<MutexGuard<'a, Term<Listener>>>,
    lease: Option<MutexGuard<'a, ()>>,
    processed: usize,
    /// Output reached the grid, even if a synchronized update is open now.
    applied: bool,
    /// Text was parsed outside a synchronized update.
    outside_text: bool,
    paste_events: bool,
}

impl Pass<'_> {
    /// Feed `bytes` of output: the working directory, then the scanned
    /// events in stream order.
    pub(crate) fn feed(&mut self, bytes: &[u8], serve: &mut impl Serve) -> Flow {
        let OutputStream {
            parts,
            parser,
            scanner,
            cwd,
            kitty,
        } = &mut *self.stream;
        if let Some(dir) = cwd.feed(bytes) {
            *lock(&parts.reported_dir) = Some(dir);
        }
        let mut handler = Handler {
            parts,
            parser,
            kitty,
            term: self.term,
            guard: &mut self.guard,
            lease: &mut self.lease,
            applied: &mut self.applied,
            outside_text: &mut self.outside_text,
            paste_events: self.paste_events,
            serve,
        };
        scanner.feed(bytes, &mut |event| handler.event(event));
        if serve.shutdown_requested() {
            return Flow::Shutdown;
        }
        self.processed += bytes.len();
        if self.processed >= MAX_LOCKED_READ {
            Flow::Capped
        } else {
            Flow::More
        }
    }

    /// End the pass: give up the lock, and redraw, but not in the middle of
    /// a synchronized update unless a frame or text before it was applied:
    /// its end, or its timeout (`flush_expired_sync`), wakes the main thread.
    pub(crate) fn finish(mut self) {
        drop(self.guard.take());
        drop(self.lease.take());
        if self.processed > 0
            && (self.applied || self.outside_text || self.stream.sync_deadline().is_none())
        {
            self.stream.parts.listener.send_event(Event::Wakeup);
        }
    }
}

/// The term, locked for the rest of the pass if it isn't yet.
fn locked<'g, 'a>(
    guard: &'g mut Option<MutexGuard<'a, Term<Listener>>>,
    term: &'a FairMutex<Term<Listener>>,
) -> &'g mut Term<Listener> {
    guard.get_or_insert_with(|| term.lock_unfair())
}

/// Handles the scanned events of one piece of output.
struct Handler<'h, 'a, S> {
    parts: &'h StreamParts,
    parser: &'h mut Processor,
    kitty: &'h mut Transfers,
    term: &'a FairMutex<Term<Listener>>,
    guard: &'h mut Option<MutexGuard<'a, Term<Listener>>>,
    lease: &'h mut Option<MutexGuard<'a, ()>>,
    applied: &'h mut bool,
    outside_text: &'h mut bool,
    paste_events: bool,
    serve: &'h mut S,
}

impl<S: Serve> Handler<'_, '_, S> {
    fn event(&mut self, event: ScanEvent<'_>) {
        match event {
            ScanEvent::Text(bytes) => self.text(bytes),
            ScanEvent::CellSizeQuery => self.cell_size_query(),
            ScanEvent::PasteEvents(on) => self.set_paste_events(on),
            ScanEvent::PasteEventsQuery => self.paste_query(),
            // What waits for other work isn't started when the pane closes.
            ScanEvent::Clipboard(_) | ScanEvent::Image(_) | ScanEvent::Graphics(_)
                if self.serve.shutdown_requested() => {}
            ScanEvent::Clipboard(body) => self.clipboard(&body),
            ScanEvent::Image(request) => self.image(request),
            ScanEvent::Graphics(request) => self.graphics(request),
        }
    }

    /// Give up the term lock and the lease, so the main thread can draw.
    fn release(&mut self) {
        drop(self.guard.take());
        drop(self.lease.take());
    }

    /// Reserve the next term lock again.
    fn reacquire(&mut self) {
        *self.lease = Some(self.term.lease());
    }

    fn text(&mut self, bytes: &[u8]) {
        let term = locked(self.guard, self.term);
        let parser = &mut *self.parser;
        let was_sync = parser.sync_timeout().sync_timeout().is_some();
        let before = parser.sync_bytes_count();
        parser.advance(term, bytes);
        let syncing = parser.sync_timeout().sync_timeout().is_some();
        // Output reached the grid although an update is open now: a frame
        // ended (even if the next one began), or text came before a BSU. The
        // scanner splits escapes, so a lone ESC or the first part of a BSU
        // isn't text.
        if was_sync {
            *self.applied |= parser.sync_bytes_count() < before + bytes.len();
        } else if !syncing && !BSU.starts_with(bytes) {
            *self.outside_text = true;
        }
    }

    fn cell_size_query(&mut self) {
        let term = locked(self.guard, self.term);
        let listener = &self.parts.listener;
        with_flushed_sync(self.parser, term, |_| {
            let size = listener.window_size();
            listener.reply(format!("\x1b[6;{};{}t", size.cell_height, size.cell_width));
        });
    }

    fn foreground(&self) -> Option<u32> {
        foreground_group(&self.parts.child_pid, &self.parts.remote)
    }

    fn set_paste_events(&mut self, on: bool) {
        let events = if on && self.paste_events {
            PasteEvents::On {
                group: self.foreground(),
            }
        } else {
            PasteEvents::Off
        };
        self.parts.listener.set_paste_events(events);
    }

    fn paste_query(&mut self) {
        let on = self.parts.listener.paste_events(self.foreground());
        let report = clipboard::mode_report(self.paste_events, on);
        let term = locked(self.guard, self.term);
        let listener = &self.parts.listener;
        with_flushed_sync(self.parser, term, |_| listener.reply(report));
    }

    fn clipboard(&mut self, body: &[u8]) {
        // Encoding a large image takes a while: let the main thread draw
        // meanwhile.
        self.release();
        let listener = &self.parts.listener;
        if let Some(answer) = listener.answer_clipboard(body) {
            listener.send_input(answer);
        }
        self.reacquire();
    }

    fn image(&mut self, request: ImageRequest) {
        let args = image::parse_args(&request.args);
        if !args.inline {
            tracing::debug!("inline image without inline=1 ignored");
            return;
        }
        let geometry = CellGeometry::from(self.parts.listener.window_size());
        // Hashing the payload and decoding take a while: let the main thread
        // draw meanwhile.
        self.release();
        // Keystrokes and replies must not wait for a stream of images, not
        // even cached ones.
        self.serve.service();
        if self.serve.shutdown_requested() {
            return;
        }
        let key = ImageKey::new(&request, geometry);
        let cached = {
            let store = lock(&self.parts.images);
            store
                .cached(key)
                .and_then(|id| Some((id, store.get(id)?.clone())))
        };
        let (id, image, inserted) = match cached {
            Some((id, image)) => {
                self.reacquire();
                (id, image, false)
            }
            None => {
                let decoded = self
                    .serve
                    .work_serving(|| decode(&request, &args, geometry))
                    .flatten();
                if self.serve.shutdown_requested() {
                    return;
                }
                self.reacquire();
                let Some(decoded) = decoded else {
                    return;
                };
                let mut store = lock(&self.parts.images);
                let id = store.insert(key, decoded);
                let image = store.get(id).expect("just inserted").clone();
                (id, image, true)
            }
        };
        let term = locked(self.guard, self.term);
        // The screen is known only once the output buffered in a
        // synchronized update is applied.
        let mut alt = false;
        let cursor_up = request.cursor_up;
        with_flushed_sync(self.parser, term, |term| {
            // `ESC 7` and `CSI A` are applied only by the flush.
            let hidden = image::rows_above_screen(term, cursor_up);
            image::place(term, id, &image, hidden);
            alt = term.mode().contains(TermMode::ALT_SCREEN);
        });
        let mut store = lock(&self.parts.images);
        store.placed(id, alt);
        // Memory only grows with new images; cache hits don't need to scan
        // the grid.
        if inserted {
            store.evict(term);
        }
    }

    fn graphics(&mut self, request: GraphicsRequest) {
        let GraphicsRequest {
            control,
            payload,
            cursor_up,
        } = request;
        let transfer = match self.kitty.accept(&control, payload) {
            Accepted::Pending => return,
            Accepted::Rejected(text) => {
                if let Some(text) = text {
                    let term = locked(self.guard, self.term);
                    let listener = &self.parts.listener;
                    with_flushed_sync(self.parser, term, |_| listener.reply(text));
                }
                return;
            }
            Accepted::Complete(transfer) => transfer,
        };
        let geometry = CellGeometry::from(self.parts.listener.window_size());
        let job = kitty::plan(&lock(&self.parts.images), transfer, geometry);
        let prepared = if job.needs_work() {
            // Decoding and scaling take a while: let the main thread draw
            // meanwhile.
            self.release();
            self.serve.service();
            if self.serve.shutdown_requested() {
                return;
            }
            let prepared = self.serve.work_serving(|| kitty::prepare(job));
            if self.serve.shutdown_requested() {
                return;
            }
            self.reacquire();
            let Some(prepared) = prepared else {
                return;
            };
            prepared
        } else {
            kitty::prepare(job)
        };
        let term = locked(self.guard, self.term);
        let images = &self.parts.images;
        let listener = &self.parts.listener;
        // The screen is known only once the output buffered in a
        // synchronized update is applied, and replies stay in stream order.
        with_flushed_sync(self.parser, term, |term| {
            if let Some(text) = kitty::apply(prepared, term, &mut lock(images), cursor_up) {
                listener.reply(text);
            }
        });
    }
}

fn decode(
    request: &ImageRequest,
    args: &image::ImageArgs,
    geometry: CellGeometry,
) -> Option<TermImage> {
    image::decode(request, args, geometry)
        .inspect_err(|err| tracing::debug!(%err, "inline image ignored"))
        .ok()
}

/// Run `action` with the output buffered in a synchronized update (DEC
/// 2026) applied first, so images and replies stay in stream order. The
/// update continues afterwards.
fn with_flushed_sync(
    parser: &mut Processor,
    term: &mut Term<Listener>,
    action: impl FnOnce(&mut Term<Listener>),
) {
    if parser.sync_timeout().sync_timeout().is_some() {
        parser.stop_sync(term);
        action(term);
        parser.advance(term, BSU);
    } else {
        action(term);
    }
}

#[cfg(test)]
mod tests {
    use std::sync::mpsc;
    use std::time::Duration;

    use alacritty_terminal::event::WindowSize;
    use alacritty_terminal::grid::Dimensions;
    use alacritty_terminal::index::{Column, Line};
    use alacritty_terminal::term;

    use super::*;
    use crate::io_loop::{LoopSender, Msg};
    use crate::palette::Palette;
    use crate::pane::{TermEvent, TermSize};
    use crate::test_support::{b64, png};

    const SIZE: TermSize = TermSize {
        columns: 20,
        lines: 3,
        cell_width: 10,
        cell_height: 20,
    };

    /// Serves nothing; work runs inline.
    #[derive(Default)]
    struct Idle {
        shutdown: bool,
    }

    impl Serve for Idle {
        fn service(&mut self) {}

        fn work_serving<R: Send>(&mut self, work: impl FnOnce() -> R + Send) -> Option<R> {
            Some(work())
        }

        fn shutdown_requested(&self) -> bool {
            self.shutdown
        }
    }

    /// The pane closes while the loop serves messages.
    #[derive(Default)]
    struct ShutdownOnService {
        shutdown: bool,
    }

    impl Serve for ShutdownOnService {
        fn service(&mut self) {
            self.shutdown = true;
        }

        fn work_serving<R: Send>(&mut self, work: impl FnOnce() -> R + Send) -> Option<R> {
            Some(work())
        }

        fn shutdown_requested(&self) -> bool {
            self.shutdown
        }
    }

    /// Checks whether the main thread could lock the term while work runs.
    struct LockCheck {
        term: Arc<FairMutex<Term<Listener>>>,
        lockable: Option<bool>,
    }

    impl Serve for LockCheck {
        fn service(&mut self) {}

        fn work_serving<R: Send>(&mut self, work: impl FnOnce() -> R + Send) -> Option<R> {
            let (tx, rx) = mpsc::channel();
            let term = self.term.clone();
            // Not scoped: a lock held forever must fail the test, not hang it.
            std::thread::spawn(move || {
                drop(term.lock());
                let _ = tx.send(());
            });
            self.lockable = Some(rx.recv_timeout(Duration::from_secs(1)).is_ok());
            Some(work())
        }

        fn shutdown_requested(&self) -> bool {
            false
        }
    }

    struct Fixture {
        term: Arc<FairMutex<Term<Listener>>>,
        stream: OutputStream,
        listener: Listener,
        events: mpsc::Receiver<TermEvent>,
        sent: mpsc::Receiver<Msg>,
        images: Arc<Mutex<ImageStore>>,
        reported_dir: Arc<Mutex<Option<ReportedDir>>>,
    }

    impl Fixture {
        fn new() -> Self {
            let (tx, events) = mpsc::channel();
            let size = WindowSize {
                num_lines: SIZE.lines,
                num_cols: SIZE.columns,
                cell_width: SIZE.cell_width,
                cell_height: SIZE.cell_height,
            };
            let listener = Listener::new(
                move |event| {
                    let _ = tx.send(event);
                },
                Palette::default(),
                size,
                "sh".into(),
            );
            let (sender, sent) = LoopSender::detached();
            listener.attach(sender);
            let term = Arc::new(FairMutex::new(Term::new(
                term::Config::default(),
                &SIZE,
                listener.clone(),
            )));
            let images = Arc::new(Mutex::new(ImageStore::default()));
            let reported_dir = Arc::new(Mutex::new(None));
            let stream = OutputStream::new(StreamParts {
                listener: listener.clone(),
                images: images.clone(),
                reported_dir: reported_dir.clone(),
                child_pid: Arc::default(),
                remote: Arc::default(),
            });
            Self {
                term,
                stream,
                listener,
                events,
                sent,
                images,
                reported_dir,
            }
        }

        /// One read pass over `bytes`, by a backend that passes the stream
        /// unchanged.
        fn pass(&mut self, bytes: &[u8], serve: &mut impl Serve) -> Flow {
            self.pass_with(bytes, serve, true)
        }

        fn pass_with(&mut self, bytes: &[u8], serve: &mut impl Serve, paste_events: bool) -> Flow {
            let mut pass = self.stream.begin(&self.term, paste_events);
            let flow = pass.feed(bytes, serve);
            pass.finish();
            flow
        }

        /// Wakeups since the last call; acknowledges them, as a snapshot does.
        fn wakeups(&self) -> usize {
            let count = self
                .events
                .try_iter()
                .filter(|e| *e == TermEvent::Wakeup)
                .count();
            self.listener.ack_wakeup();
            count
        }

        /// Replies sent to the program so far, in order.
        fn replies(&self) -> String {
            self.sent
                .try_iter()
                .filter_map(|msg| match msg {
                    Msg::Reply(bytes) => Some(String::from_utf8_lossy(&bytes).into_owned()),
                    _ => None,
                })
                .collect()
        }

        /// Line `line`, with `#` for each image cell.
        fn line(&self, line: usize) -> String {
            let term = self.term.lock();
            let grid = term.grid();
            let row = &grid[Line(line as i32)];
            let text: String = (0..grid.columns())
                .map(|c| {
                    let cell = &row[Column(c)];
                    if image::image_cell_ref(cell).is_some() {
                        '#'
                    } else {
                        cell.c
                    }
                })
                .collect();
            text.trim_end().to_owned()
        }

        fn image_cells(&self) -> usize {
            (0..SIZE.lines as usize)
                .map(|l| self.line(l).matches('#').count())
                .sum()
        }
    }

    /// An inline image two cells wide, one high.
    fn inline_image() -> Vec<u8> {
        let mut bytes = b"\x1b]1337;File=inline=1;width=2;height=1:".to_vec();
        bytes.extend(b64(&png(1, 1)));
        bytes.push(0x07);
        bytes
    }

    #[test]
    fn image_and_replies_stay_in_order_inside_a_synchronized_update() {
        let mut f = Fixture::new();
        let image = inline_image();
        let (first, rest) = image.split_at(image.len() / 2);
        let mut serve = Idle::default();

        let mut bytes = b"\x1b[?2026hA\x1b[16t".to_vec();
        bytes.extend(first);
        assert_eq!(f.pass(&bytes, &mut serve), Flow::More);
        assert_eq!(f.wakeups(), 0, "inside the update");

        let mut bytes = rest.to_vec();
        bytes.push(b'B');
        f.pass(&bytes, &mut serve);
        assert_eq!(f.wakeups(), 0, "the image doesn't end the update");

        f.pass(b"\x1b[?2026l", &mut serve);
        assert_eq!(f.wakeups(), 1, "the update's end");
        assert_eq!(f.line(0), "A##B");
        assert_eq!(f.replies(), "\x1b[6;20;10t");
    }

    #[test]
    fn finished_frame_wakes_although_the_next_began() {
        let mut f = Fixture::new();
        f.pass(
            b"\x1b[?2026hone\x1b[?2026l\x1b[?2026htwo",
            &mut Idle::default(),
        );
        assert_eq!(f.wakeups(), 1);
        assert_eq!(f.line(0), "one");
    }

    #[test]
    fn text_before_a_synchronized_update_wakes_at_once() {
        let mut f = Fixture::new();
        f.pass(b"one\x1b[?2026htwo", &mut Idle::default());
        assert_eq!(f.wakeups(), 1);
        assert_eq!(f.line(0), "one");
    }

    #[test]
    fn kitty_query_and_da1_reply_in_stream_order() {
        let mut f = Fixture::new();
        f.pass(
            b"\x1b_Ga=q,i=31,f=32,s=1,v=1;AAAAAA==\x1b\\\x1b[c",
            &mut Idle::default(),
        );
        assert_eq!(f.replies(), "\x1b_Gi=31;OK\x1b\\\x1b[?6c");
    }

    #[test]
    fn shutdown_before_an_image_places_nothing() {
        let mut f = Fixture::new();
        let mut serve = Idle { shutdown: true };
        assert_eq!(f.pass(&inline_image(), &mut serve), Flow::Shutdown);
        assert_eq!(f.image_cells(), 0);
        assert!(lock(&f.images).is_empty());
    }

    #[test]
    fn shutdown_while_serving_stops_the_pass() {
        let mut f = Fixture::new();
        let mut serve = ShutdownOnService::default();
        assert_eq!(f.pass(&inline_image(), &mut serve), Flow::Shutdown);
        assert_eq!(f.image_cells(), 0);
        assert!(lock(&f.images).is_empty());
    }

    #[test]
    fn term_is_lockable_while_an_image_decodes() {
        let mut f = Fixture::new();
        let mut serve = LockCheck {
            term: f.term.clone(),
            lockable: None,
        };
        f.pass(&inline_image(), &mut serve);
        assert_eq!(serve.lockable, Some(true));
        assert_eq!(f.image_cells(), 2, "placed after the decode");
    }

    #[test]
    fn paste_events_follow_the_flag() {
        let mut f = Fixture::new();
        f.pass_with(b"\x1b[?5522h", &mut Idle::default(), true);
        assert!(f.listener.paste_events(None));
        f.pass_with(b"\x1b[?5522l", &mut Idle::default(), true);
        assert!(!f.listener.paste_events(None));

        f.pass_with(b"\x1b[?5522h\x1b[?5522$p", &mut Idle::default(), false);
        assert!(
            !f.listener.paste_events(None),
            "the backend rewrites the stream"
        );
        assert_eq!(f.replies(), "\x1b[?5522;0$y");
    }

    #[test]
    fn osc7_updates_the_reported_directory() {
        let mut f = Fixture::new();
        f.pass(b"\x1b]7;file://box/home/me\x1b\\", &mut Idle::default());
        assert_eq!(
            *lock(&f.reported_dir),
            Some(ReportedDir::Posix("/home/me".into()))
        );
    }

    #[test]
    fn sync_deadline_follows_the_update() {
        let mut f = Fixture::new();
        assert_eq!(f.stream.sync_deadline(), None);
        f.pass(b"\x1b[?2026hx", &mut Idle::default());
        assert!(f.stream.sync_deadline().is_some_and(|t| t > Instant::now()));
        f.stream.flush_expired_sync(&f.term);
        assert_eq!(f.line(0), "", "not flushed before its deadline");
        f.pass(b"\x1b[?2026l", &mut Idle::default());
        assert_eq!(f.stream.sync_deadline(), None);
        assert_eq!(f.line(0), "x");
    }
}
