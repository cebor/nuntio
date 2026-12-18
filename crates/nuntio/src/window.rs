//! Per-window state: tabs of split panes, layout (tab bar + terminal area),
//! and the keyboard state that belongs to the window. Pointer input is in
//! `window_pointer`, putting frames together in `window_frame`.

use std::collections::{HashMap, HashSet};
use std::sync::Arc;
use std::time::{Duration, Instant};

use nuntio_config::{Config, StatusBarPosition, StatusItem, TabTitle};
use nuntio_render::{CellMetrics, Rect, Renderer, UiRect, UiText};
use nuntio_term::{Snapshot, TermHandle, TermMode, TermSize};
use winit::dpi::{PhysicalPosition, PhysicalSize};
use winit::event::Modifiers;
use winit::keyboard::PhysicalKey;
use winit::window::{Fullscreen, Window};

use crate::actions::Bindings;
use crate::banner::Banner;
use crate::event::PaneId;
use crate::input;
use crate::menu::{Anchor, Menu, MenuEntry, MenuKind, MenuSection, UpdateStage, View};
use crate::mux::MuxPane;
use crate::mux::agents::SessionKey;
use crate::mux::herdr::AgentStatus;
use crate::pane_tree::{Direction, Layout, PaneTree};
use crate::render_health::RenderHealth;
use crate::search_bar::SearchBar;
use crate::shell_words::PathSyntax;
use crate::shells::ShellChoice;
use crate::status_bar::{Stats, StatusBar};
use crate::style::{BLACK, Palette, UiMetrics, WHITE};
use crate::tab_bar::{TabBar, TabBarOptions};
use crate::tab_title::{self, TitleInfo};
use crate::tabs::Tabs;
use crate::wsl::Distro;

#[path = "window_frame.rs"]
mod frame;
#[path = "window_pointer.rs"]
mod pointer;

pub use pointer::{MouseState, TabDrag};

pub const DEFAULT_TITLE: &str = "nuntio";
const BLINK_INTERVAL: Duration = Duration::from_millis(530);
/// Height of the macOS title bar that holds the traffic lights, in logical
/// pixels. A tab bar in it must be at least as high to keep them centered.
const TITLEBAR_HEIGHT: f64 = 28.0;
/// How long a tab title is reused before the process info is read again.
const TITLE_REFRESH: Duration = Duration::from_millis(250);
/// A new pane is shown once its output has paused this long, so the shell's
/// startup output (a greeting, the prompt) appears in one frame.
const REVEAL_QUIET: Duration = Duration::from_millis(20);
/// Output is drawn once it has paused this long, so a line a program writes
/// in pieces (curl's progress bar) appears whole instead of half-written with
/// the cursor inside it.
const OUTPUT_QUIET: Duration = Duration::from_millis(4);
/// Latest time output is drawn after its first wakeup, however long the
/// program keeps writing: about one frame at 60 Hz.
const OUTPUT_MAX: Duration = Duration::from_millis(16);
/// Latest time a new pane is shown, however busy or silent its shell is.
const REVEAL_MAX: Duration = Duration::from_millis(300);
/// Cells a pane grows or shrinks per resize shortcut, so each press is
/// clearly visible.
const RESIZE_STEP_CELLS: u32 = 2;
/// Output a pane sends this soon after a resize is its redraw for the new
/// size (a shell reprints its prompt on SIGWINCH, ConPTY repaints), not
/// activity worth marking its tab for.
const RESIZE_REDRAW: Duration = Duration::from_secs(1);
/// Holds back frames after a new tab or split opens, until its shell has
/// drawn its first screen. Otherwise the window flashes the empty pane and
/// then the startup output line by line, as each read of the pty is drawn.
#[derive(Debug, Clone, Copy)]
pub struct Reveal {
    pane: PaneId,
    /// Show the pane by then even if the shell is still busy.
    deadline: Instant,
    /// Output has arrived; show the pane unless more comes before then.
    settle: Option<Instant>,
}

impl Reveal {
    fn new(pane: PaneId, now: Instant) -> Self {
        Self {
            pane,
            deadline: now + REVEAL_MAX,
            settle: None,
        }
    }

    /// Output from the held pane pushes the reveal back.
    fn output(&mut self, now: Instant) {
        self.settle = Some(now + REVEAL_QUIET);
    }

    /// When the pane is shown.
    pub fn due(&self) -> Instant {
        self.settle.map_or(self.deadline, |s| s.min(self.deadline))
    }
}

/// Output of the active tab that has no frame yet. The frame waits until no
/// output arrived for `OUTPUT_QUIET`, at most until `deadline`.
#[derive(Debug, Clone, Copy)]
pub struct HeldOutput {
    /// Drawn by then however long the output goes on.
    deadline: Instant,
    /// When to look again whether more output arrived.
    check: Instant,
    /// The active tab's output generation at the last look.
    generation: u64,
}

impl HeldOutput {
    fn new(now: Instant, generation: u64) -> Self {
        Self {
            deadline: now + OUTPUT_MAX,
            check: now + OUTPUT_QUIET,
            generation,
        }
    }

    /// When the hold is looked at next.
    fn due(&self) -> Instant {
        self.check
    }

    /// Look at the hold at its check time: true if the output paused (the
    /// generation didn't change) or the deadline passed; otherwise wait
    /// another `OUTPUT_QUIET`, never past the deadline.
    fn settled(&mut self, now: Instant, generation: u64) -> bool {
        if generation == self.generation || now >= self.deadline {
            return true;
        }
        self.generation = generation;
        self.check = (now + OUTPUT_QUIET).min(self.deadline);
        false
    }
}

/// Holds frames back while the active tab's output is still arriving
/// (`HeldOutput`), except the first frame after the window was resized.
#[derive(Debug, Default)]
struct OutputHold {
    output: Option<HeldOutput>,
    /// The window changed size and no frame has shown it yet. The frame on
    /// screen is stretched or cut off and a drag must be followed live, so
    /// the next frame is drawn even with output held.
    resize_unshown: bool,
}

impl OutputHold {
    /// Output arrived: hold frames until it pauses. A running hold keeps
    /// its deadline.
    fn output_arrived(&mut self, now: Instant, generation: u64) {
        if self.output.is_none() {
            self.output = Some(HeldOutput::new(now, generation));
        }
    }

    /// The window changed size: draw its next frame at once.
    fn resized(&mut self) {
        self.resize_unshown = true;
    }

    /// A frame was presented: it showed the current size.
    fn presented(&mut self) {
        self.resize_unshown = false;
    }

    /// Frames wait for the held output to pause.
    fn holds(&self) -> bool {
        self.output.is_some() && !self.resize_unshown
    }

    /// When held output is looked at next.
    fn due(&self) -> Option<Instant> {
        self.output.map(|held| held.due())
    }

    /// Look at held output at `now`: true once it paused or hit its
    /// deadline; then it gets its frame. Unrelated to `resize_unshown`.
    fn settled(&mut self, now: Instant, generation: u64) -> bool {
        let settled = self
            .output
            .as_mut()
            .is_some_and(|held| held.settled(now, generation));
        if settled {
            self.output = None;
        }
        settled
    }
}

pub struct Pane {
    pub id: PaneId,
    pub term: TermHandle,
    /// The WSL distribution the shell runs in, so it takes Linux paths.
    pub wsl: Option<Distro>,
    /// Its name in the shell menu, for the `shell` status bar item.
    pub shell_name: String,
    /// The shell it runs when that isn't the configured one (chosen in the
    /// shell menu, or the fallback after the configured one failed); splits
    /// run it too. `None`: the configured shell, the settings tab or a command.
    pub shell: Option<ShellChoice>,
    /// Title set by the application (OSC 0/2).
    pub title: Option<String>,
    /// Fixed tab title of a helper pane (`Launch::Helper`'s name: "Notes",
    /// "Settings"), shown in every `tabs.title` mode.
    fixed_title: Option<&'static str>,
    /// Whether `title` was set while a program ran in the foreground, not
    /// the shell at its prompt. Cleared when the shell is seen at its prompt.
    title_from_program: bool,
    /// The multiplexer session nuntio started in this pane from the shell
    /// menu; `None` for any other pane (a multiplexer started by hand is
    /// found by its process name, see `mux::pane_mux`).
    pub mux: Option<MuxPane>,
    /// Current grid size, to skip redundant resizes.
    size: Option<TermSize>,
    /// When the grid size last changed.
    resized: Option<Instant>,
    /// The last computed title: reading the process info on every frame
    /// would cost several syscalls per tab under heavy output.
    title_cache: Option<CachedTitle>,
}

struct CachedTitle {
    mode: TabTitle,
    title: String,
    computed: Instant,
}

impl CachedTitle {
    /// The title, if it is recent enough and for this mode.
    fn get(&self, mode: TabTitle, now: Instant) -> Option<&str> {
        (self.mode == mode && now < self.expiry()).then_some(self.title.as_str())
    }

    fn expiry(&self) -> Instant {
        self.computed + TITLE_REFRESH
    }
}

/// Whether a new title of `pane` in tab `index` is on screen: tabs show
/// their focused pane's title, and without a tab bar only the active tab's
/// title (the window title) is used.
pub fn title_shown(
    index: usize,
    active: usize,
    pane: PaneId,
    focused: PaneId,
    bar_visible: bool,
) -> bool {
    pane == focused && (bar_visible || index == active)
}

impl Pane {
    pub fn new(
        id: PaneId,
        term: TermHandle,
        shell_name: String,
        wsl: Option<Distro>,
        shell: Option<ShellChoice>,
        fixed_title: Option<&'static str>,
    ) -> Self {
        Self {
            id,
            term,
            wsl,
            shell_name,
            shell,
            title: None,
            title_from_program: false,
            fixed_title,
            size: None,
            resized: None,
            title_cache: None,
            mux: None,
        }
    }

    /// How the shell in this pane reads a path.
    pub fn path_syntax(&self) -> PathSyntax {
        PathSyntax::of(self.wsl.is_some(), &self.term.process_name())
    }

    /// A WSL pane's directory as a Linux path (`/x`, `~`, `~/x`): what
    /// nuntio-wsl reported, else what the shell reported (OSC 7, OSC 9;9) or
    /// its title shows.
    pub fn wsl_dir(&self) -> Option<String> {
        self.term.remote_directory().or_else(|| {
            crate::wsl::linux_dir(self.term.reported_directory(), self.title.as_deref())
        })
    }

    /// Set the application's title (OSC 0/2); `None` resets it. Records
    /// whether a program, not the shell at its prompt, set it. Returns
    /// whether anything changed.
    pub fn set_title(&mut self, title: Option<String>) -> bool {
        let from_program = title.is_some() && self.term.foreground_is_shell() == Some(false);
        if self.title == title && self.title_from_program == from_program {
            return false;
        }
        self.title = title;
        self.title_from_program = from_program;
        self.title_cache = None;
        true
    }

    /// The tab title, and when it expires if it came from the cache (it
    /// may be stale then, so it should be looked at again).
    pub fn cached_title(&mut self, mode: TabTitle, now: Instant) -> (String, Option<Instant>) {
        if let Some(cache) = &self.title_cache
            && let Some(title) = cache.get(mode, now)
        {
            return (title.to_owned(), Some(cache.expiry()));
        }
        let title = self.title(mode);
        self.title_cache = Some(CachedTitle {
            mode,
            title: title.clone(),
            computed: now,
        });
        (title, None)
    }

    fn title(&mut self, mode: TabTitle) -> String {
        if let Some(title) = self.fixed_title {
            return title.to_owned();
        }
        let wants_directory = matches!(mode, TabTitle::Auto | TabTitle::Path);
        let foreground = self.term.foreground_info(wants_directory);
        let shell_idle = (mode == TabTitle::Auto)
            .then(|| self.term.foreground_is_shell())
            .flatten();
        if shell_idle == Some(true) {
            // Back at the prompt: a later program has not set this title.
            self.title_from_program = false;
        }
        let info = TitleInfo {
            application: self.title.clone(),
            program_title: self.title_from_program,
            process: foreground.process_name,
            directory: foreground.working_directory,
            shell_idle,
        };
        tab_title::title(
            mode,
            info,
            dirs::home_dir().as_deref(),
            &crate::link::local_host(),
        )
    }

    /// Current grid size, once the pane has been laid out.
    #[cfg(feature = "debug-server")]
    pub fn grid_size(&self) -> Option<TermSize> {
        self.size
    }

    fn resize(&mut self, size: TermSize) {
        if self.size != Some(size) {
            self.size = Some(size);
            self.resized = Some(Instant::now());
            self.term.resize(size);
        }
    }

    /// Whether output arriving at `now` is the redraw for a recent resize.
    /// Then its wakeup is acknowledged, so the pane's next output wakes the
    /// app again.
    pub fn ack_resize_redraw(&self, now: Instant) -> bool {
        let redraw = self.resized.is_some_and(|at| now < at + RESIZE_REDRAW);
        if redraw {
            self.term.ack_wakeup();
        }
        redraw
    }
}

/// The panes of one tab and how they are split.
pub struct TabContent {
    pub tree: PaneTree,
    pub panes: Vec<Pane>,
    pub focused: PaneId,
}

impl TabContent {
    pub fn new(pane: Pane) -> Self {
        Self {
            tree: PaneTree::new(pane.id),
            focused: pane.id,
            panes: vec![pane],
        }
    }

    pub fn pane(&self, id: PaneId) -> Option<&Pane> {
        self.panes.iter().find(|p| p.id == id)
    }

    pub fn pane_mut(&mut self, id: PaneId) -> Option<&mut Pane> {
        self.panes.iter_mut().find(|p| p.id == id)
    }

    pub fn focused_pane(&self) -> &Pane {
        self.pane(self.focused).expect("focused pane exists")
    }

    pub fn contains(&self, id: PaneId) -> bool {
        self.pane(id).is_some()
    }
}

/// Cursor blinking, only while the application asks for it (DECSCUSR).
pub struct Blink {
    pub active: bool,
    pub visible: bool,
    pub next_toggle: Instant,
}

impl Blink {
    /// Show the cursor and restart the interval, e.g. after typing.
    pub fn reset(&mut self) {
        self.visible = true;
        self.next_toggle = Instant::now() + BLINK_INTERVAL;
    }
}

/// How the window frame is provided, which decides whether our tab bar
/// must stay visible (to drag the window) and leave room for buttons.
#[derive(Debug, Clone, Copy, PartialEq)]
pub enum Chrome {
    /// Normal system decorations.
    System,
    /// No decorations (our own header, or WSLg): the tab bar moves the
    /// window, edges resize it.
    Undecorated,
    /// macOS transparent title bar: tab bar sits in it, right of the buttons.
    #[cfg_attr(not(target_os = "macos"), allow(dead_code))]
    TitlebarInset { left: f64 },
}

impl Chrome {
    /// Whether nuntio cuts the window's rounded corners itself. Windows 11
    /// (via DWM) and macOS round their windows on their own.
    pub fn draws_corners(self) -> bool {
        cfg!(target_os = "linux") && self == Chrome::Undecorated
    }
}

pub struct WindowState {
    /// Cell buffers of the last frame's snapshots, reused so a frame doesn't
    /// allocate them again.
    shot_pool: Vec<Snapshot>,
    pub window: Arc<Window>,
    pub renderer: Renderer,
    pub tabs: Tabs<TabContent>,
    pub chrome: Chrome,
    /// The window was created transparent, so `window.opacity` can apply.
    pub transparent: bool,
    pub modifiers: Modifiers,
    /// Held keys nuntio used itself (shortcuts, the find bar), whose
    /// release a program must not see either.
    pub used_keys: HashSet<PhysicalKey>,
    pub mouse: MouseState,
    pub focused: bool,
    /// Uncommitted IME text, shown at the cursor.
    pub preedit: Option<String>,
    /// The find bar, searching the focused pane.
    pub search: Option<SearchBar>,
    /// The open menu: the actions, the shells or the tabs.
    pub menu: Option<Menu>,
    /// The most urgent status of each herdr session's agents, for the tab
    /// markers.
    pub agent_status: HashMap<SessionKey, AgentStatus>,
    pub blink: Blink,
    /// Skipped and lost frames, and the look-out for a GPU.
    pub health: RenderHealth,
    /// A bell already asked for attention and nobody has looked since.
    pub attention_requested: bool,
    /// A frame showed cached tab titles; redraw once they expire so they
    /// catch up with the processes.
    pub title_refresh: Option<Instant>,
    /// Output of the active tab waiting until it pauses, and whether a
    /// resize still needs its frame.
    output_hold: OutputHold,
    /// A new pane waiting for its shell's first screen; frames are held.
    pub reveal: Option<Reveal>,
    /// Cell the IME candidate window was last anchored to.
    ime_cell: Option<(u32, u32)>,
    /// The status bar as of the last new sample, to skip redraws that
    /// wouldn't change it.
    status_drawn: Option<(Vec<UiRect>, Vec<UiText>)>,
    title: String,
    /// A newer release exists: the tab bar shows a badge.
    pub update_badge: bool,
    /// First tab the tab bar shows when not all fit.
    pub tab_scroll: usize,
    /// Outer size before full screen, unless the window was maximized then:
    /// a drag out of full screen puts it back under the pointer.
    windowed_size: Option<PhysicalSize<u32>>,
    /// The window's own surface, painted in the terminal background where
    /// frames don't cover it.
    #[cfg(windows)]
    window_background: crate::window_background::WindowBackground,
}

impl WindowState {
    pub fn new(
        window: Arc<Window>,
        renderer: Renderer,
        first: Pane,
        chrome: Chrome,
        transparent: bool,
    ) -> Self {
        #[cfg(windows)]
        let window_background = crate::window_background::WindowBackground::new(&window);
        Self {
            shot_pool: Vec::new(),
            window,
            renderer,
            tabs: Tabs::new(TabContent::new(first)),
            chrome,
            transparent,
            modifiers: Modifiers::default(),
            used_keys: HashSet::new(),
            mouse: MouseState::default(),
            focused: true,
            preedit: None,
            search: None,
            menu: None,
            agent_status: HashMap::new(),
            blink: Blink {
                active: false,
                visible: true,
                next_toggle: Instant::now(),
            },
            health: RenderHealth::default(),
            attention_requested: false,
            title_refresh: None,
            output_hold: OutputHold::default(),
            reveal: None,
            ime_cell: None,
            status_drawn: None,
            title: String::new(),
            update_badge: false,
            tab_scroll: 0,
            windowed_size: None,
            #[cfg(windows)]
            window_background,
        }
    }

    pub fn content(&self) -> &TabContent {
        &self.tabs.active().content
    }

    /// The output generations of the active tab's panes, summed: changes
    /// when any of them had output.
    fn active_output_generation(&self) -> u64 {
        self.content()
            .panes
            .iter()
            .fold(0, |sum, p| sum.wrapping_add(p.term.output_generation()))
    }

    pub fn content_mut(&mut self) -> &mut TabContent {
        &mut self.tabs.active_mut().content
    }

    /// The panes of all tabs.
    pub fn panes(&self) -> impl Iterator<Item = &Pane> {
        self.tabs.iter().flat_map(|tab| &tab.content.panes)
    }

    /// A pane of any tab.
    pub fn pane(&self, id: PaneId) -> Option<&Pane> {
        self.panes().find(|pane| pane.id == id)
    }

    /// The terminal of the focused pane in the active tab.
    pub fn term(&self) -> &TermHandle {
        &self.content().focused_pane().term
    }

    /// The open find bar and the terminal it searches.
    pub fn search_and_term(&mut self) -> Option<(&mut SearchBar, &TermHandle)> {
        let term = &self.tabs.active().content.focused_pane().term;
        Some((self.search.as_mut()?, term))
    }

    /// Current grid size of the focused pane.
    pub fn grid(&self) -> TermSize {
        self.content().focused_pane().size.unwrap_or(TermSize {
            columns: 1,
            lines: 1,
            cell_width: 1,
            cell_height: 1,
        })
    }

    /// Keep showing the current frame until `pane`, the new focused pane,
    /// has drawn its first screen.
    pub fn hold_reveal(&mut self, pane: PaneId, now: Instant) {
        self.reveal = Some(Reveal::new(pane, now));
    }

    /// Output from `pane`. True if it is the held pane, which is then
    /// ready for the next wakeup without being drawn.
    pub fn reveal_output(&mut self, pane: PaneId, now: Instant) -> bool {
        match &mut self.reveal {
            Some(reveal) if reveal.pane == pane => {
                reveal.output(now);
                if let Some(p) = self.content().pane(pane) {
                    p.term.ack_wakeup();
                }
                true
            }
            _ => false,
        }
    }

    /// Output arrived in the active tab: hold its frame until the output
    /// pauses (`run_timers`). Later wakeups keep the hold that is running.
    pub fn output_arrived(&mut self, now: Instant) {
        let generation = self.active_output_generation();
        self.output_hold.output_arrived(now, generation);
    }

    /// Output is still arriving and the window wasn't resized since the
    /// last frame: frames wait until the output pauses.
    pub fn output_holds(&self) -> bool {
        self.output_hold.holds()
    }

    /// The window changed size: its next frame is drawn even while output is
    /// held, so the content follows a drag of the window edge.
    pub fn show_resize(&mut self) {
        self.output_hold.resized();
    }

    /// A frame reached the screen.
    pub fn frame_presented(&mut self) {
        self.output_hold.presented();
    }

    /// Whether frames are still held back. Ends the hold once it is due,
    /// or once the held pane is no longer the focused one.
    pub fn reveal_holds(&mut self, now: Instant) -> bool {
        let Some(reveal) = self.reveal else {
            return false;
        };
        let holds = now < reveal.due() && self.content().focused == reveal.pane;
        if !holds {
            self.reveal = None;
        }
        holds
    }

    fn scale(&self) -> f64 {
        self.window.scale_factor()
    }

    /// Cell sizes and scale factor the UI is laid out with.
    pub fn ui_metrics(&self) -> UiMetrics {
        UiMetrics {
            cell: self.renderer.cell_metrics(),
            small: self.renderer.small_cell_metrics(),
            scale: self.scale(),
        }
    }

    pub fn bar_visible(&self, config: &Config) -> bool {
        self.tabs.len() > 1 || !config.tabs.hide_when_single || self.chrome != Chrome::System
    }

    /// The tab bar, if shown.
    pub fn tab_bar(&self, config: &Config) -> Option<TabBar> {
        self.bar_visible(config).then(|| self.tab_layout())
    }

    /// The tab bar as it is laid out when shown.
    fn tab_layout(&self) -> TabBar {
        // macOS hides the window buttons in full screen.
        let (left_inset, min_height) = match self.chrome {
            Chrome::TitlebarInset { left } if left > 0.0 && self.window.fullscreen().is_none() => {
                (left * self.scale(), TITLEBAR_HEIGHT * self.scale())
            }
            _ => (0.0, 0.0),
        };
        TabBar::new(
            self.window.inner_size().width as f32,
            self.tabs.len(),
            self.ui_metrics(),
            TabBarOptions {
                left_inset: left_inset as f32,
                min_height: min_height as f32,
                window_controls: self.chrome == Chrome::Undecorated,
                drag_area: self.chrome != Chrome::System,
                update_badge: self.update_badge,
                scroll: self.tab_scroll,
            },
        )
    }

    /// Scroll the tab bar so it shows the active tab.
    pub fn reveal_active_tab(&mut self) {
        let bar = self.tab_layout();
        let first = bar.reveal(self.tabs.active_index());
        if first != bar.visible_tabs().start {
            self.window.request_redraw();
        }
        // Also normalizes a value beyond the last possible first tab.
        self.tab_scroll = first;
    }

    /// Scroll the tab bar by `tabs`, positive towards the last tab.
    pub fn scroll_tabs(&mut self, tabs: isize) {
        let bar = self.tab_layout();
        let first = bar.scroll_target(tabs);
        if first == bar.visible_tabs().start {
            return;
        }
        self.tab_scroll = first;
        // Other content moved under the pointer.
        let bar = self.tab_layout();
        self.mouse.hovered_bar = self
            .mouse
            .position
            .and_then(|pos| bar.hit(pos.x as f32, pos.y as f32));
        self.window.request_redraw();
    }

    /// Top edge and height of the status bar, if shown.
    fn status_bar_bounds(&self, config: &Config) -> Option<(f32, f32)> {
        if !config.status_bar.visible() {
            return None;
        }
        let height = StatusBar::height(self.ui_metrics());
        let top = match config.status_bar.position {
            StatusBarPosition::Top => self.tab_bar(config).map_or(0.0, |bar| bar.height),
            StatusBarPosition::Bottom => self.window.inner_size().height as f32 - height,
        };
        Some((top, height))
    }

    /// The status bar, if shown.
    fn status_bar(&self, config: &Config, stats: &Stats, datetime: &str) -> Option<StatusBar> {
        let (top, _) = self.status_bar_bounds(config)?;
        let shell = &self.content().focused_pane().shell_name;
        let bar = StatusBar::new(
            self.window.inner_size().width as f32,
            top,
            &config.status_bar.arranged_items(),
            stats,
            datetime,
            shell,
            self.ui_metrics(),
        );
        Some(bar.with_active(self.menu_kind().and_then(MenuKind::status_item)))
    }

    /// What the open menu lists.
    pub fn menu_kind(&self) -> Option<MenuKind> {
        self.menu.as_ref().map(Menu::kind)
    }

    /// The window as the menu is laid out in it.
    pub fn menu_view(&self) -> View {
        let size = self.window.inner_size();
        View {
            window: (size.width as f32, size.height as f32),
            metrics: self.ui_metrics(),
        }
    }

    /// Open the menu of all actions: below or above the `actions` status
    /// bar item, or, without one, at the top of the terminal area.
    pub fn open_actions_menu(&mut self, config: &Config, stats: &Stats, bindings: &Bindings) {
        let anchor = self
            .status_item_anchor(config, stats, StatusItem::Actions)
            .unwrap_or_else(|| self.centered_anchor(config));
        self.show_menu(Menu::new(anchor, bindings));
    }

    /// Open the menu of shells `names` for a new tab, followed by the
    /// multiplexer sections `extra`: below the tab bar's "+" with
    /// `at_new_tab`, otherwise at the `shell` status bar item, the
    /// `actions` one or the "+", or at the top of the terminal area.
    pub fn open_shell_menu(
        &mut self,
        config: &Config,
        stats: &Stats,
        bindings: &Bindings,
        names: &[String],
        extra: &[MenuSection],
        at_new_tab: bool,
    ) {
        let anchor = if at_new_tab {
            self.new_tab_anchor(config)
        } else {
            self.status_item_anchor(config, stats, StatusItem::Shell)
                .or_else(|| self.status_item_anchor(config, stats, StatusItem::Actions))
                .or_else(|| self.new_tab_anchor(config))
        };
        let anchor = anchor.unwrap_or_else(|| self.centered_anchor(config));
        self.show_menu(Menu::shells(
            anchor,
            names,
            config.notes.in_shell_menu,
            extra,
            bindings,
        ));
    }

    /// Rebuild the open shell menu with new multiplexer sections, keeping
    /// its place and selection. Nothing when another menu, or none, is open.
    pub fn refresh_shell_menu(
        &mut self,
        config: &Config,
        names: &[String],
        extra: &[MenuSection],
        bindings: &Bindings,
    ) {
        let Some(old) = self.menu.as_ref().filter(|m| m.kind() == MenuKind::Shells) else {
            return;
        };
        let mut menu = Menu::shells(
            old.anchor(),
            names,
            config.notes.in_shell_menu,
            extra,
            bindings,
        );
        menu.keep_position(old);
        if self.menu.as_ref() != Some(&menu) {
            self.menu = Some(menu);
            self.window.request_redraw();
        }
    }

    /// Open the list of herdr agents at the `agents` status bar item, or
    /// at the top of the terminal area.
    pub fn open_agents_menu(&mut self, config: &Config, stats: &Stats, entries: &[MenuEntry]) {
        let anchor = self
            .status_item_anchor(config, stats, StatusItem::Agents)
            .unwrap_or_else(|| self.centered_anchor(config));
        self.show_menu(Menu::agents(anchor, entries));
    }

    /// Open the update menu at the tab bar's badge (`at_badge`) or the
    /// `update` status bar item, whichever is shown, preferring the one
    /// clicked; else at the top of the terminal area.
    pub fn open_update_menu(
        &mut self,
        config: &Config,
        stats: &Stats,
        version: &str,
        stage: UpdateStage,
        at_badge: bool,
    ) {
        let badge = || self.update_badge_anchor(config);
        let item = || self.status_item_anchor(config, stats, StatusItem::Update);
        let anchor = if at_badge {
            badge().or_else(item)
        } else {
            item().or_else(badge)
        }
        .unwrap_or_else(|| self.centered_anchor(config));
        self.show_menu(Menu::update(anchor, version, stage));
    }

    /// Below the tab bar's update badge, while it is shown.
    fn update_badge_anchor(&self, config: &Config) -> Option<Anchor> {
        let bar = self.tab_bar(config).filter(|_| self.update_badge)?;
        Some(Anchor {
            x: bar.badge_x(),
            y: bar.height,
            opens_up: false,
            centered: false,
        })
    }

    /// Below or above the status bar `item`, if it is shown.
    fn status_item_anchor(
        &self,
        config: &Config,
        stats: &Stats,
        item: StatusItem,
    ) -> Option<Anchor> {
        let (top, height) = self.status_bar_bounds(config)?;
        let (x, _) = self
            .status_bar(config, stats, &datetime(config))?
            .item_bounds(item)?;
        let opens_up = config.status_bar.position == StatusBarPosition::Bottom;
        Some(Anchor {
            x,
            y: if opens_up { top } else { top + height },
            opens_up,
            centered: false,
        })
    }

    /// Below the tab bar's "+" button, if the tab bar is shown.
    fn new_tab_anchor(&self, config: &Config) -> Option<Anchor> {
        let bar = self.tab_bar(config)?;
        Some(Anchor {
            x: bar.new_tab_x(),
            y: bar.height,
            opens_up: false,
            centered: false,
        })
    }

    /// Open the list of all tabs below the tab bar's ⌄ button, if the bar
    /// overflows.
    pub fn open_tab_menu(&mut self, config: &Config) {
        let Some(bar) = self.tab_bar(config).filter(TabBar::overflows) else {
            return;
        };
        let titles: Vec<String> = self
            .tab_labels(config)
            .into_iter()
            .map(|label| label.title)
            .collect();
        let anchor = Anchor {
            x: bar.tab_list_x(),
            y: bar.height,
            opens_up: false,
            centered: false,
        };
        let menu = Menu::tabs(anchor, &titles, self.tabs.active_index(), self.menu_view());
        self.show_menu(menu);
    }

    /// Centered at the top of the terminal area.
    fn centered_anchor(&self, config: &Config) -> Anchor {
        Anchor {
            x: 0.0,
            y: self.terminal_area(config).y,
            opens_up: false,
            centered: true,
        }
    }

    /// Show `menu` instead of any open one.
    fn show_menu(&mut self, menu: Menu) {
        self.menu = Some(menu);
        // Nothing under the menu reacts to the pointer.
        self.mouse.hover_link = None;
        self.mouse.hovered_bar = None;
        self.window.request_redraw();
    }

    /// Close the open menu (actions or shells), if any.
    pub fn close_menu(&mut self) {
        if self.menu.take().is_some() {
            self.window.request_redraw();
        }
    }

    /// Close the tab list menu: its entries are tab indices, which a
    /// closed or opened tab shifts.
    pub fn close_tab_menu(&mut self) {
        if self.menu_kind() == Some(MenuKind::Tabs) {
            self.close_menu();
        }
    }

    /// Whether the status bar looks different from the last time this
    /// was asked, e.g. after a new sample. Most samples change nothing
    /// visible (same rounded values, a clock without seconds), and a whole
    /// frame per second would keep an idle terminal busy.
    pub fn status_bar_changed(&mut self, config: &Config, stats: &Stats) -> bool {
        let datetime = datetime(config);
        // Colors come from the theme, which redraws on its own when it
        // changes; fixed ones compare the rest.
        let palette = Palette::new(BLACK, WHITE);
        let drawn = self
            .status_bar(config, stats, &datetime)
            .map(|bar| bar.draw(stats, &datetime, &palette, config.status_bar.rainbow));
        if drawn == self.status_drawn {
            return false;
        }
        self.status_drawn = drawn;
        true
    }

    /// The status bar item at `pos`, for clicks.
    pub fn status_item_at(
        &self,
        config: &Config,
        stats: &Stats,
        pos: PhysicalPosition<f64>,
    ) -> Option<StatusItem> {
        if !self.status_bar_contains(config, pos) {
            return None;
        }
        self.status_bar(config, stats, &datetime(config))?
            .item_at(pos.x as f32)
    }

    /// The pointer is over the status bar.
    pub fn status_bar_contains(&self, config: &Config, pos: PhysicalPosition<f64>) -> bool {
        self.status_bar_bounds(config)
            .is_some_and(|(top, height)| pos.y as f32 >= top && (pos.y as f32) < top + height)
    }

    /// Area between the tab bar and the status bar that the panes share.
    fn terminal_area(&self, config: &Config) -> Rect {
        let size = self.window.inner_size();
        let bar = self.tab_bar(config).map_or(0.0, |bar| bar.height);
        let status = self.status_bar_bounds(config).map_or(0.0, |(_, h)| h);
        let y = match config.status_bar.position {
            StatusBarPosition::Top => bar + status,
            StatusBarPosition::Bottom => bar,
        };
        Rect {
            x: 0.0,
            y,
            width: size.width as f32,
            height: (size.height as f32 - bar - status).max(0.0),
        }
    }

    /// Thickness of the lines between panes.
    fn divider_width(&self) -> f32 {
        self.ui_metrics().hairline()
    }

    /// Pane layout of the active tab.
    pub fn layout(&self, config: &Config) -> Layout {
        self.content()
            .tree
            .layout(self.terminal_area(config), self.divider_width())
    }

    /// Padding around each pane's grid in physical pixels.
    fn padding(&self, config: &Config) -> (f32, f32) {
        let p = config.window.padding;
        let scale = self.scale();
        (
            (p.x as f64 * scale).round() as f32,
            (p.y as f64 * scale).round() as f32,
        )
    }

    /// Top-left corner of a pane's grid.
    pub fn grid_origin(&self, config: &Config, rect: Rect) -> (f32, f32) {
        let (pad_x, pad_y) = self.padding(config);
        (rect.x + pad_x, rect.y + pad_y)
    }

    /// Inner window size for the configured grid (`window.columns` and
    /// `window.lines`) in a single pane, with the bars around it.
    pub fn size_for_grid(&self, config: &Config) -> PhysicalSize<u32> {
        let bars = self.tab_bar(config).map_or(0.0, |bar| bar.height)
            + self.status_bar_bounds(config).map_or(0.0, |(_, h)| h);
        let (width, height) = window_size(
            (config.window.columns, config.window.lines),
            self.renderer.cell_metrics(),
            self.padding(config),
            bars,
        );
        PhysicalSize::new(width, height)
    }

    /// Smallest inner window size: `MIN_GRID` cells in a single pane. The
    /// tab bar counts even while hidden, so the tab count doesn't change it.
    pub fn min_size(&self, config: &Config) -> PhysicalSize<u32> {
        let bars =
            self.tab_layout().height + self.status_bar_bounds(config).map_or(0.0, |(_, h)| h);
        let (width, height) =
            min_window_size(self.renderer.cell_metrics(), self.padding(config), bars);
        PhysicalSize::new(width, height)
    }

    /// Tell the window manager the smallest size; call when cell size,
    /// padding or the bars change.
    pub fn update_min_size(&self, config: &Config) {
        self.window.set_min_inner_size(Some(self.min_size(config)));
    }

    /// Whether the window is minimized or empty; see `is_layout_frozen`.
    pub fn layout_frozen(&self) -> bool {
        let size = self.window.inner_size();
        is_layout_frozen(size.width, size.height, self.window.is_minimized())
    }

    /// After the renderer was given up on, try drawing again: something
    /// changed (resize, focus, the window was shown).
    pub fn retry_renderer(&mut self) {
        if self.health.retry() {
            self.window.request_redraw();
        }
    }

    /// Drop every cached tab title, so the next frame computes them all.
    /// Refreshing only the expired ones would leave others cached, which
    /// would schedule yet another refresh, tab after tab.
    pub fn invalidate_titles(&mut self) {
        for tab in self.tabs.iter_mut() {
            for pane in &mut tab.content.panes {
                pane.title_cache = None;
            }
        }
        self.title_refresh = None;
    }

    /// Fit every pane's terminal to its area, in all tabs.
    pub fn resize_terms(&mut self, config: &Config) {
        if self.layout_frozen() {
            return;
        }
        let area = self.terminal_area(config);
        let gap = self.divider_width();
        let padding = self.padding(config);
        let cell = self.renderer.cell_metrics();
        for tab in self.tabs.iter_mut() {
            let content = &mut tab.content;
            let layout = content.tree.layout(area, gap);
            for (id, rect) in layout.panes {
                if let Some(pane) = content.pane_mut(id) {
                    pane.resize(grid_size(rect, padding, cell));
                }
            }
        }
        self.reveal_active_tab();
    }

    /// Fit the window and the terminals to changed cell size, padding or
    /// bars, and draw.
    pub fn refit(&mut self, config: &Config) {
        self.update_min_size(config);
        self.resize_terms(config);
        self.window.request_redraw();
    }

    /// Draw the fonts at `size` on a display with the scale factor `scale`.
    pub fn apply_font(&mut self, config: &Config, size: f32, scale: f64) {
        self.renderer.set_font_size(size, scale);
        self.refit(config);
    }

    /// The pointer is over the find bar.
    pub fn search_bar_contains(&self, config: &Config, pos: PhysicalPosition<f64>) -> bool {
        let Some(bar) = &self.search else {
            return false;
        };
        let rect = self.layout(config).rect(self.content().focused);
        rect.is_some_and(|rect| bar.contains(rect, self.ui_metrics(), pos.x as f32, pos.y as f32))
    }

    /// Bottom edge of the banner: above a status bar at the bottom.
    fn banner_bottom(&self, config: &Config) -> f32 {
        match (config.status_bar.position, self.status_bar_bounds(config)) {
            (StatusBarPosition::Bottom, Some((top, _))) => top,
            _ => self.window.inner_size().height as f32,
        }
    }

    /// The pointer is over the notification banner.
    pub fn banner_contains(
        &self,
        config: &Config,
        banner: &Banner,
        pos: PhysicalPosition<f64>,
    ) -> bool {
        banner.contains(pos.y as f32, self.banner_bottom(config), self.ui_metrics())
    }

    /// Add `text` to the query of the find bar. Returns false if the bar
    /// is closed.
    pub fn search_append(&mut self, text: &str) -> bool {
        let Some((bar, term)) = self.search_and_term() else {
            return false;
        };
        bar.append(text, term);
        self.window.request_redraw();
        true
    }

    /// Type `text` where the keyboard types: into the find bar while it
    /// is open, otherwise into the focused pane.
    pub fn type_text(&mut self, text: &str) {
        if !self.search_append(text) {
            self.type_bytes(text.as_bytes().to_vec());
        }
    }

    /// Send typed input to the focused pane, as the keyboard would.
    pub fn type_bytes(&mut self, bytes: Vec<u8>) {
        let term = self.term();
        term.clear_selection();
        term.write(bytes);
        self.blink.reset();
    }

    /// Re-place the IME candidate window at the next frame, e.g. after the
    /// scale factor changed.
    pub fn invalidate_ime_area(&mut self) {
        self.ime_cell = None;
    }

    /// Forget per-pane pointer and IME state after focus moves.
    pub fn reset_focus_state(&mut self) {
        self.search = None;
        self.mouse.hover_link = None;
        self.mouse.selecting = false;
        self.mouse.autoscroll = None;
        self.mouse.reported_buttons.clear();
        self.mouse.last_reported_cell = None;
        self.ime_cell = None;
        self.window.request_redraw();
    }

    pub fn select_next_tab(&mut self) {
        self.select_tab((self.tabs.active_index() + 1) % self.tabs.len());
    }

    pub fn select_previous_tab(&mut self) {
        let len = self.tabs.len();
        self.select_tab((self.tabs.active_index() + len - 1) % len);
    }

    /// Move the focus to the pane next to the focused one.
    pub fn focus_neighbor(&mut self, config: &Config, direction: Direction) {
        let focused = self.content().focused;
        // A zoomed pane has no visible neighbors: find them in the split
        // layout and leave zoom only if there is one.
        let zoomed = self.content().tree.is_zoomed();
        if zoomed {
            self.content_mut().tree.toggle_zoom(focused);
        }
        match PaneTree::neighbor(focused, direction, &self.layout(config)) {
            Some(id) => {
                self.focus_pane(id);
                if zoomed {
                    self.resize_terms(config);
                }
            }
            None if zoomed => self.content_mut().tree.toggle_zoom(focused),
            None => {}
        }
    }

    /// Show the focused pane alone, or return to the split layout.
    pub fn toggle_zoom(&mut self, config: &Config) {
        let content = self.content_mut();
        content.tree.toggle_zoom(content.focused);
        self.resize_terms(config);
    }

    /// Grow or shrink the focused pane towards `direction`.
    pub fn resize_pane(&mut self, config: &Config, direction: Direction) {
        let layout = self.layout(config);
        let cell = self.renderer.cell_metrics();
        let step = match direction {
            Direction::Left | Direction::Right => RESIZE_STEP_CELLS * cell.width,
            Direction::Up | Direction::Down => RESIZE_STEP_CELLS * cell.height,
        } as f32;
        let content = self.content_mut();
        content
            .tree
            .resize(content.focused, direction, step, &layout);
        self.resize_terms(config);
    }

    /// Open the find bar. A selected piece of a line becomes the query.
    pub fn open_search(&mut self) {
        let selection = self
            .term()
            .selection_text()
            .map(|text| text.trim_end_matches(['\r', '\n']).to_owned())
            .filter(|text| !text.trim().is_empty() && !text.contains('\n'));
        self.search.get_or_insert_with(SearchBar::new);
        if let Some(text) = selection
            && let Some((bar, term)) = self.search_and_term()
        {
            term.clear_selection();
            bar.set_query(text, term);
        }
    }

    pub fn toggle_fullscreen(&mut self) {
        // Borderless is the native full screen (its own Space) on macOS.
        let fullscreen = self.window.fullscreen().is_some();
        if !fullscreen {
            self.windowed_size = (!self.window.is_maximized()).then(|| self.window.outer_size());
        }
        let target = (!fullscreen).then_some(Fullscreen::Borderless(None));
        self.window.set_fullscreen(target);
        // The maximize button changes its icon; a toggle doesn't always
        // resize the window (e.g. without a window manager).
        self.window.request_redraw();
    }

    /// Maximized or full screen: the window covers the screen, its edges
    /// don't resize it and the maximize button shows the restore icon.
    pub fn fills_screen(&self) -> bool {
        self.window.is_maximized() || self.window.fullscreen().is_some()
    }

    /// The maximize button and a double click on the tab bar: leave full
    /// screen, else maximize or restore.
    pub fn toggle_maximized(&self) {
        if self.window.fullscreen().is_some() {
            self.window.set_fullscreen(None);
        } else {
            self.window.set_maximized(!self.window.is_maximized());
        }
    }

    /// Leave full screen because free tab bar space is dragged with the
    /// pointer at `pos`: the window gets its size from before back and
    /// moves so the pointer keeps its relative spot in the tab bar, as when
    /// a maximized window is dragged away. Where windows can't be placed
    /// (Wayland), the compositor places it.
    fn leave_fullscreen_for_drag(&mut self, pos: PhysicalPosition<f64>) {
        let origin = self.window.inner_position().ok();
        let full_width = self.window.inner_size().width.max(1);
        self.window.set_fullscreen(None);
        if let (Some(origin), Some(size)) = (origin, self.windowed_size.take()) {
            let x = pos.x * f64::from(size.width) / f64::from(full_width);
            self.window.set_outer_position(PhysicalPosition::new(
                origin.x + (pos.x - x).round() as i32,
                origin.y,
            ));
        }
    }

    /// Run the timers that are due at `now` (cursor blinking, title
    /// refresh, autoscroll, reveal, held output, link modifier, held frames
    /// of a busy GPU) and return when the next one is, including the GPU
    /// probe's wakeup (which the caller runs).
    pub fn run_timers(&mut self, config: &Config, now: Instant) -> Option<Instant> {
        if self.blink.active && now >= self.blink.next_toggle {
            self.blink.visible = !self.blink.visible;
            self.blink.next_toggle = now + BLINK_INTERVAL;
            self.window.request_redraw();
        }
        if self.title_refresh.is_some_and(|t| now >= t) {
            // The redraw computes fresh titles and schedules no further one.
            self.invalidate_titles();
            self.window.request_redraw();
        }
        self.step_autoscroll(config, now);
        if self.reveal.is_some() && !self.reveal_holds(now) {
            self.window.request_redraw();
        }
        if self.output_hold.due().is_some_and(|due| now >= due) {
            let generation = self.active_output_generation();
            if self.output_hold.settled(now, generation) {
                self.window.request_redraw();
            }
        }
        if self.mouse.link_press.run_timer(now) {
            // The redraw refreshes the link, which asks the multiplexer now.
            self.window.request_redraw();
        }
        if self.health.redraw_due(now) {
            self.window.request_redraw();
        }
        [
            self.reveal.map(|reveal| reveal.due()),
            self.blink.active.then_some(self.blink.next_toggle),
            self.title_refresh,
            self.output_hold.due(),
            self.mouse.autoscroll.map(|scroll| scroll.next),
            self.mouse.link_press.due(),
            self.health.next_wakeup(),
        ]
        .into_iter()
        .flatten()
        .min()
    }

    /// Switch tabs, telling applications that asked about focus changes.
    pub fn select_tab(&mut self, index: usize) {
        if index >= self.tabs.len() {
            return;
        }
        if index != self.tabs.active_index() {
            self.send_focus(false);
            self.tabs.select(index);
            self.attention_requested = false;
            // A divider of the old tab can't be dragged on in the new one.
            self.mouse.divider_drag = None;
            self.send_focus(true);
            self.reset_focus_state();
        }
        self.reveal_active_tab();
    }

    /// Move keyboard focus to another pane of the active tab.
    pub fn focus_pane(&mut self, id: PaneId) {
        if id == self.content().focused || !self.content().contains(id) {
            return;
        }
        self.send_focus(false);
        self.content_mut().focused = id;
        self.send_focus(true);
        self.reset_focus_state();
    }

    /// Report focus in/out to the focused terminal if it enabled that mode.
    pub fn send_focus(&self, focused: bool) {
        let term = self.term();
        if self.focused && term.mode().contains(TermMode::FOCUS_IN_OUT) {
            term.send(input::focus_report(focused));
        }
    }
}

/// The status bar's date and time, now.
fn datetime(config: &Config) -> String {
    // Validated when the config was loaded, so formatting can't fail.
    jiff::fmt::strtime::format(
        &config.status_bar.datetime_format,
        &jiff::ZonedDateTime::now(),
    )
    .unwrap_or_default()
}

/// Window size for a grid of `columns`×`lines` cells plus padding and
/// `bars` (the height of the tab and status bars); the inverse of
/// `grid_size`.
fn window_size(
    (columns, lines): (u16, u16),
    cell: CellMetrics,
    padding: (f32, f32),
    bars: f32,
) -> (u32, u32) {
    let width = columns as f32 * cell.width as f32 + 2.0 * padding.0;
    let height = lines as f32 * cell.height as f32 + 2.0 * padding.1 + bars;
    (width.ceil() as u32, height.ceil() as u32)
}

/// A zero-sized or minimized window has no usable layout; Windows reports
/// 0x0 or 160x28 when minimized.
pub fn is_layout_frozen(width: u32, height: u32, minimized: Option<bool>) -> bool {
    width == 0 || height == 0 || minimized == Some(true)
}

/// Whether a bell should ask for the user's attention: only while the
/// pane isn't in view, and once per burst until the user looks again.
pub fn wants_attention(tab_active: bool, window_focused: bool, already_requested: bool) -> bool {
    (!tab_active || !window_focused) && !already_requested
}

/// Smallest window, in cells, so the grids never collapse.
const MIN_GRID: (u16, u16) = (20, 4);

/// Smallest inner window size that holds `MIN_GRID` in a single pane.
fn min_window_size(cell: CellMetrics, padding: (f32, f32), bars: f32) -> (u32, u32) {
    window_size(MIN_GRID, cell, padding, bars)
}

/// How many cells fit into a pane, minus padding.
fn grid_size(rect: Rect, padding: (f32, f32), cell: CellMetrics) -> TermSize {
    let fit = |available: f32, pad: f32, cell: u32| {
        (((available - 2.0 * pad).max(0.0) as u32) / cell).clamp(1, u16::MAX as u32) as u16
    };
    TermSize {
        columns: fit(rect.width, padding.0, cell.width),
        lines: fit(rect.height, padding.1, cell.height),
        cell_width: cell.width.min(u16::MAX as u32) as u16,
        cell_height: cell.height.min(u16::MAX as u32) as u16,
    }
}

#[cfg(test)]
mod tests {
    use crate::style::test_metrics::*;

    use super::*;

    #[test]
    fn titles_matter_for_the_focused_pane_of_a_visible_tab() {
        let (a, b) = (PaneId(1), PaneId(2));
        assert!(title_shown(0, 0, a, a, false)); // active tab, no bar: window title
        assert!(!title_shown(1, 0, a, a, false)); // background tab, no bar
        assert!(title_shown(1, 0, a, a, true)); // background tab, bar shown
        assert!(!title_shown(0, 0, b, a, true)); // unfocused pane
    }

    #[test]
    fn reveal_waits_for_output_to_pause_but_not_forever() {
        let now = Instant::now();
        let mut reveal = Reveal::new(PaneId(1), now);
        assert_eq!(reveal.due(), now + REVEAL_MAX, "silent shell");

        let ms = Duration::from_millis;
        reveal.output(now + ms(50));
        assert_eq!(reveal.due(), now + ms(50) + REVEAL_QUIET);
        reveal.output(now + ms(60));
        assert_eq!(reveal.due(), now + ms(60) + REVEAL_QUIET, "more output");

        reveal.output(now + REVEAL_MAX - ms(1));
        assert_eq!(reveal.due(), now + REVEAL_MAX, "busy shell");
    }

    #[test]
    fn held_output_waits_for_a_pause_but_not_past_its_deadline() {
        let now = Instant::now();
        let mut held = HeldOutput::new(now, 1);
        assert_eq!(held.due(), now + OUTPUT_QUIET);
        assert!(held.settled(now + OUTPUT_QUIET, 1), "output paused");

        let mut held = HeldOutput::new(now, 1);
        assert!(!held.settled(now + OUTPUT_QUIET, 2), "more output");
        assert_eq!(held.due(), now + 2 * OUTPUT_QUIET);
        assert!(held.settled(held.due(), 2), "then a pause");

        let mut held = HeldOutput::new(now, 1);
        let mut generation = 1;
        let mut checks = 0;
        loop {
            generation += 1;
            checks += 1;
            let due = held.due();
            if held.settled(due, generation) {
                assert_eq!(due, now + OUTPUT_MAX, "endless output");
                break;
            }
            assert!(checks < 4, "never drawn");
        }
    }

    #[test]
    fn a_resized_window_is_drawn_while_output_is_held() {
        let now = Instant::now();
        let mut hold = OutputHold::default();
        hold.output_arrived(now, 1);
        assert!(hold.holds(), "output still arriving");
        hold.resized();
        assert!(!hold.holds(), "the new size is drawn at once");
        hold.output_arrived(now, 2);
        assert!(
            !hold.holds(),
            "the shell's redraw for the new size doesn't hold it back"
        );
        hold.presented();
        assert!(hold.holds(), "once shown, output holds frames again");
        assert!(
            hold.settled(now + OUTPUT_MAX, 3),
            "held output still gets its frame"
        );
        assert!(!hold.holds());
    }

    #[test]
    fn cached_titles_expire_and_follow_the_mode() {
        let now = Instant::now();
        let cache = CachedTitle {
            mode: TabTitle::Auto,
            title: "~/code".into(),
            computed: now,
        };
        assert_eq!(cache.get(TabTitle::Auto, now), Some("~/code"));
        assert_eq!(cache.get(TabTitle::Process, now), None, "other mode");
        assert_eq!(
            cache.get(TabTitle::Auto, now + TITLE_REFRESH),
            None,
            "expired"
        );
    }

    #[test]
    fn grid_fits_cells_inside_the_padding() {
        let rect = Rect {
            x: 0.0,
            y: 0.0,
            width: 105.0,
            height: 65.0,
        };
        let size = grid_size(rect, (2.0, 2.0), CELL);
        assert_eq!((size.columns, size.lines), (10, 3));
        assert_eq!((size.cell_width, size.cell_height), (10, 20));
    }

    #[test]
    fn window_size_fits_the_grid_exactly() {
        let (width, height) = window_size((80, 24), CELL, (8.0, 6.0), 30.0);
        assert_eq!((width, height), (816, 522));
        let rect = Rect {
            x: 0.0,
            y: 30.0,
            width: width as f32,
            height: height as f32 - 30.0,
        };
        let size = grid_size(rect, (8.0, 6.0), CELL);
        assert_eq!((size.columns, size.lines), (80, 24));
    }

    #[test]
    fn grid_never_collapses_to_zero() {
        let rect = Rect {
            x: 0.0,
            y: 0.0,
            width: 30.0,
            height: 30.0,
        };
        let size = grid_size(rect, (200.0, 200.0), CELL);
        assert_eq!((size.columns, size.lines), (1, 1));
    }

    #[test]
    fn layout_is_frozen_when_minimized_or_empty() {
        assert!(is_layout_frozen(0, 10, None));
        assert!(is_layout_frozen(10, 0, None));
        assert!(is_layout_frozen(160, 28, Some(true)));
        assert!(!is_layout_frozen(160, 28, Some(false)));
        assert!(!is_layout_frozen(160, 28, None));
    }

    #[test]
    fn attention_is_requested_once_per_burst() {
        assert!(wants_attention(false, true, false));
        assert!(wants_attention(true, false, false));
        assert!(!wants_attention(true, true, false));
        assert!(!wants_attention(false, false, true));
    }

    #[test]
    fn min_size_holds_twenty_by_four_cells() {
        let (width, height) = min_window_size(CELL, (8.0, 6.0), 30.0);
        assert_eq!((width, height), (216, 122));
        let rect = Rect {
            x: 0.0,
            y: 30.0,
            width: width as f32,
            height: height as f32 - 30.0,
        };
        let size = grid_size(rect, (8.0, 6.0), CELL);
        assert_eq!((size.columns, size.lines), (20, 4));
    }
}
