//! Status bar layout and drawing: system graphs, date and time, the
//! focused pane's shell, a newer release. It is laid out in the cells of
//! the small UI font (`UiMetrics::small`).

use std::collections::VecDeque;

use nuntio_config::StatusItem;
use nuntio_render::{UiRect, UiText};
use nuntio_term::Rgb;
use unicode_width::UnicodeWidthStr;

use crate::actions::Action;
use crate::menu::MenuKind;
use crate::style::{Palette, UiMetrics, luminance, mix, outline, rect};
use crate::sysmon::Sample;

/// Samples kept per graph: one minute at one sample per second.
const HISTORY: usize = 60;
/// Space above and below the text, in logical pixels.
const BAR_PADDING: f64 = 4.0;
/// Width of a sparkline, in cells.
const GRAPH_CELLS: usize = 6;
/// Space between two items, in cells.
const GAP_CELLS: usize = 2;
/// Width of an item's icon, in cells.
const ICON_CELLS: usize = 2;
/// What the `actions` item says.
const ACTIONS_LABEL: &str = "Actions";
/// Network graphs scale to at least this rate, so idle chatter stays flat.
const MIN_NET_SCALE: f32 = 1024.0;
/// The battery graph keeps one of this many samples: one per minute, so
/// it spans about an hour.
const BATTERY_EVERY: usize = 60;

/// The most recent values of one graph, oldest first.
#[derive(Debug, Clone, Default)]
struct History(VecDeque<f32>);

impl History {
    fn push(&mut self, value: f32) {
        if self.0.len() == HISTORY {
            self.0.pop_front();
        }
        self.0.push_back(value);
    }

    /// The newest `n` values, oldest first.
    fn recent(&self, n: usize) -> impl Iterator<Item = f32> + '_ {
        self.0.iter().skip(self.0.len().saturating_sub(n)).copied()
    }

    fn max(&self, n: usize) -> f32 {
        self.recent(n).fold(0.0, f32::max)
    }
}

/// Collected samples: graph histories and the latest reading, and the
/// version of a newer release.
#[derive(Debug, Clone, Default)]
pub struct Stats {
    cpu: History,
    memory: History,
    down: History,
    up: History,
    battery: History,
    /// Samples with a battery level so far, to thin out its history.
    battery_samples: usize,
    latest: Sample,
    update: Option<String>,
    /// herdr agents that need attention, and the color of the most urgent.
    agents: Option<(String, Rgb)>,
}

impl Stats {
    pub fn push(&mut self, sample: Sample) {
        if let Some(cpu) = sample.cpu {
            self.cpu.push(cpu);
        }
        if let Some(memory) = sample.memory {
            self.memory
                .push(memory.used as f32 / memory.total.max(1) as f32 * 100.0);
        }
        if let Some(net) = sample.network {
            self.down.push(net.down as f32);
            self.up.push(net.up as f32);
        }
        if let Some(battery) = sample.battery {
            if self.battery_samples.is_multiple_of(BATTERY_EVERY) {
                self.battery.push(battery.level);
            }
            self.battery_samples += 1;
        }
        self.latest = sample;
    }

    /// Forget the samples, e.g. when the bar is turned off.
    pub fn clear(&mut self) {
        *self = Self {
            update: self.update.take(),
            agents: self.agents.take(),
            ..Self::default()
        };
    }

    /// The version of a newer release, for the `update` item.
    pub fn set_update(&mut self, version: Option<String>) {
        self.update = version;
    }

    /// The summary of herdr's agents and the color of the most urgent
    /// state, for the `agents` item.
    pub fn set_agents(&mut self, agents: Option<(String, Rgb)>) {
        self.agents = agents;
    }
}

#[derive(Debug, Clone)]
pub struct StatusBar {
    pub top: f32,
    pub height: f32,
    width: f32,
    padding: f32,
    /// The bar is laid out in the small UI font (`small`); the terminal
    /// font's cell (`cell`) is a bit larger.
    metrics: UiMetrics,
    /// Items that fit, left to right.
    slots: Vec<Slot>,
    /// The open menu: its item is shown as pressed.
    active: Option<MenuKind>,
}

#[derive(Debug, Clone)]
struct Slot {
    item: StatusItem,
    /// Left edge.
    x: f32,
    width: f32,
    /// A spring separates it from the previous item.
    spring_before: bool,
    /// What it shows, left to right.
    parts: Vec<Part>,
}

/// The menu a status item opens, and which shows it pressed while open.
pub fn menu_of(item: StatusItem) -> Option<MenuKind> {
    match item {
        StatusItem::Actions => Some(MenuKind::Actions),
        StatusItem::Shell => Some(MenuKind::Shells),
        StatusItem::Agents => Some(MenuKind::Agents),
        StatusItem::Update => Some(MenuKind::Update),
        StatusItem::Cpu
        | StatusItem::Memory
        | StatusItem::Network
        | StatusItem::Battery
        | StatusItem::Datetime
        | StatusItem::Spring => None,
    }
}

/// What a click on `item` does.
pub fn click_action(item: StatusItem) -> Option<Action> {
    menu_of(item)?.opener()
}

/// A drawn icon, `ICON_CELLS` wide.
#[derive(Debug, Clone, Copy, PartialEq)]
enum Icon {
    Cpu,
    Memory,
    Network,
    Clock,
    Menu,
    Shell,
    Battery { level: f32, charging: bool },
}

/// A graph of a history, `GRAPH_CELLS` wide.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Graph {
    Cpu,
    Memory,
    Battery,
    Network,
}

/// A piece of an item, some cells wide.
#[derive(Debug, Clone, PartialEq)]
enum Part {
    Icon(Icon),
    Gap(usize),
    /// An arrow centered over `cells` cells.
    Arrow {
        glyph: &'static str,
        cells: usize,
    },
    Graph(Graph),
    /// Text in `cells` cells, in `color` or the value color.
    Text {
        text: String,
        cells: usize,
        color: Option<Rgb>,
    },
}

impl Part {
    fn cells(&self) -> usize {
        match *self {
            Part::Icon(_) => ICON_CELLS,
            Part::Gap(cells) | Part::Arrow { cells, .. } | Part::Text { cells, .. } => cells,
            Part::Graph(_) => GRAPH_CELLS,
        }
    }
}

/// What `item` shows, or `None` if it has no data and is left out (no
/// battery, no update). Values have a fixed width so items don't shift as
/// the numbers change.
fn parts(item: StatusItem, stats: &Stats, datetime: &str, shell: &str) -> Option<Vec<Part>> {
    let value = |text: String, cells| Part::Text {
        text,
        cells,
        color: None,
    };
    let label = |text: &str| Part::Text {
        text: text.to_owned(),
        cells: text.width(),
        color: None,
    };
    let latest = &stats.latest;
    Some(match item {
        // icon graph " 100%"
        StatusItem::Cpu => {
            let cpu = latest.cpu.map_or("--".into(), |cpu| format!("{cpu:.0}%"));
            vec![
                Part::Icon(Icon::Cpu),
                Part::Gap(1),
                Part::Graph(Graph::Cpu),
                Part::Gap(1),
                value(format!("{cpu:>4}"), 4),
            ]
        }
        // icon graph " 12.3G"
        StatusItem::Memory => {
            let memory = latest.memory.map_or("--".into(), |m| format_gib(m.used));
            vec![
                Part::Icon(Icon::Memory),
                Part::Gap(1),
                Part::Graph(Graph::Memory),
                Part::Gap(1),
                value(format!("{memory:>5}"), 5),
            ]
        }
        // icon "↓1.2M " graph " ↑ 30K": download left of the graph, upload
        // right of it.
        StatusItem::Network => {
            let (down, up) = latest.network.map_or(("--".into(), "--".into()), |net| {
                (format_rate(net.down), format_rate(net.up))
            });
            vec![
                Part::Icon(Icon::Network),
                Part::Gap(1),
                Part::Arrow {
                    glyph: "↓",
                    cells: 1,
                },
                value(format!("{down:>4}"), 4),
                Part::Gap(1),
                Part::Graph(Graph::Network),
                Part::Gap(1),
                Part::Arrow {
                    glyph: "↑",
                    cells: 1,
                },
                value(format!("{up:>4}"), 4),
            ]
        }
        // icon graph " 100%"
        StatusItem::Battery => {
            let battery = latest.battery?;
            let level = format!("{:.0}%", battery.level);
            vec![
                Part::Icon(Icon::Battery {
                    level: battery.level,
                    charging: battery.plugged_in,
                }),
                Part::Gap(1),
                Part::Graph(Graph::Battery),
                Part::Gap(1),
                value(format!("{level:>4}"), 4),
            ]
        }
        // icon "Fri 25 Sep 10:50"
        StatusItem::Datetime => vec![Part::Icon(Icon::Clock), Part::Gap(1), label(datetime)],
        // icon "Actions"
        StatusItem::Actions => vec![Part::Icon(Icon::Menu), Part::Gap(1), label(ACTIONS_LABEL)],
        // icon "PowerShell 7"
        StatusItem::Shell => vec![Part::Icon(Icon::Shell), Part::Gap(1), label(shell)],
        // ↑ "0.1.6"
        StatusItem::Update => vec![
            Part::Arrow {
                glyph: "↑",
                cells: ICON_CELLS,
            },
            Part::Gap(1),
            label(stats.update.as_deref()?),
        ],
        // "●" "1 blocked · 2 working"
        StatusItem::Agents => {
            let (summary, color) = stats.agents.as_ref()?;
            vec![
                Part::Text {
                    text: "●".into(),
                    cells: ICON_CELLS,
                    color: Some(*color),
                },
                Part::Gap(1),
                label(summary),
            ]
        }
        StatusItem::Spring => Vec::new(),
    })
}

/// A piece of the bar to lay out.
#[derive(Debug, Clone, Copy, PartialEq)]
enum Piece {
    /// An item this wide.
    Item(f32),
    Spring,
}

impl StatusBar {
    /// Height of the bar, which is laid out in the small UI font.
    pub fn height(metrics: UiMetrics) -> f32 {
        metrics.small.height as f32 + 2.0 * metrics.logical(BAR_PADDING)
    }

    /// Lay out `items` in a bar of `width` pixels whose top edge is at
    /// `top`, in the small UI font. Springs share the free space. Items
    /// without data to show (no battery, no update) are left out. `shell`
    /// names the focused pane's shell.
    pub fn new(
        width: f32,
        top: f32,
        items: &[StatusItem],
        stats: &Stats,
        datetime: &str,
        shell: &str,
        metrics: UiMetrics,
    ) -> Self {
        let cell = metrics.small;
        let padding = metrics.logical(BAR_PADDING);
        let height = Self::height(metrics);
        let cw = cell.width as f32;
        let shown: Vec<(StatusItem, Vec<Part>)> = items
            .iter()
            .filter_map(|&item| Some((item, parts(item, stats, datetime, shell)?)))
            .collect();
        let width_of = |parts: &[Part]| parts.iter().map(Part::cells).sum::<usize>() as f32 * cw;
        let pieces: Vec<Piece> = shown
            .iter()
            .map(|(item, parts)| match item {
                StatusItem::Spring => Piece::Spring,
                _ => Piece::Item(width_of(parts)),
            })
            .collect();
        let mut positions = layout(width, cw, GAP_CELLS as f32 * cw, &pieces).into_iter();
        let mut slots = Vec::new();
        let mut spring_before = false;
        for (item, parts) in shown {
            if item == StatusItem::Spring {
                spring_before = true;
            } else if let Some(x) = positions.next().flatten() {
                slots.push(Slot {
                    item,
                    x,
                    width: width_of(&parts),
                    spring_before,
                    parts,
                });
                spring_before = false;
            }
        }
        Self {
            top,
            height,
            width,
            padding,
            metrics,
            slots,
            active: None,
        }
    }

    /// The bar with the item of `menu`, the open menu, shown as pressed.
    pub fn with_active(self, menu: Option<MenuKind>) -> Self {
        Self {
            active: menu,
            ..self
        }
    }

    /// Left edge and width of `item`, if the bar shows it.
    pub fn item_bounds(&self, item: StatusItem) -> Option<(f32, f32)> {
        let slot = self.slots.iter().find(|s| s.item == item)?;
        Some((slot.x, slot.width))
    }

    /// The item at `x`, for clicks.
    pub fn item_at(&self, x: f32) -> Option<StatusItem> {
        self.slots
            .iter()
            .find(|s| x >= s.x && x < s.x + s.width)
            .map(|s| s.item)
    }

    /// With `rainbow`, each item gets its own hue; separators and graph
    /// tracks stay neutral.
    pub fn draw(
        &self,
        stats: &Stats,
        palette: &Palette,
        rainbow: bool,
    ) -> (Vec<UiRect>, Vec<UiText>) {
        let &Palette {
            background,
            foreground,
            bar: bar_bg,
            separator,
            ..
        } = palette;
        // Muted, so the bar stays in the background.
        let colors = Colors {
            background: bar_bg,
            label: mix(foreground, background, 0.55),
            value: mix(foreground, background, 0.25),
            track: mix(bar_bg, foreground, 0.06),
            graph: mix(bar_bg, foreground, 0.45),
            graph_alt: mix(bar_bg, foreground, 0.25),
            separator,
            pressed: mix(bar_bg, foreground, 0.14),
        };
        let mut out = Output {
            rects: vec![rect(0.0, self.top, self.width, self.height, bar_bg)],
            texts: Vec::new(),
        };
        // A thin line in the middle of the gap between neighbouring items;
        // springs separate items by space alone.
        let gap = GAP_CELLS as f32 * self.metrics.small.width as f32;
        let (line_top, line_height) = self.graph_box();
        let stroke = self.stroke();
        for slot in self.slots.iter().skip(1).filter(|s| !s.spring_before) {
            out.rects.push(rect(
                (slot.x - (gap + stroke) / 2.0).round(),
                line_top,
                stroke,
                line_height,
                colors.separator,
            ));
        }
        // Behind the item, one gap wide on each side.
        if let Some(slot) = self
            .slots
            .iter()
            .find(|s| self.active.is_some() && menu_of(s.item) == self.active)
        {
            let pad = gap / 2.0;
            out.rects.push(rect(
                (slot.x - pad).max(0.0),
                self.top,
                slot.width + 2.0 * pad,
                self.height,
                colors.pressed,
            ));
        }
        let n = self.slots.len();
        for (i, slot) in self.slots.iter().enumerate() {
            let colors = if rainbow {
                colors.rainbow(i, n)
            } else {
                colors
            };
            self.draw_slot(&mut out, slot, stats, &colors);
        }
        (out.rects, out.texts)
    }

    /// Draw the parts of `slot`, left to right.
    fn draw_slot(&self, out: &mut Output, slot: &Slot, stats: &Stats, colors: &Colors) {
        let cw = self.metrics.small.width as f32;
        let text_y = self.top + self.padding;
        let mut cell = 0;
        for part in &slot.parts {
            let x = slot.x + cell as f32 * cw;
            match part {
                Part::Icon(icon) => match *icon {
                    Icon::Cpu => self.cpu_icon(out, x, colors),
                    Icon::Memory => self.memory_icon(out, x, colors),
                    Icon::Network => self.network_icon(out, x, colors),
                    Icon::Clock => self.clock_icon(out, x, colors),
                    Icon::Menu => self.menu_icon(out, x, colors),
                    Icon::Shell => self.shell_icon(out, x, colors),
                    Icon::Battery { level, charging } => {
                        self.battery_icon(out, x, level, charging, colors);
                    }
                },
                Part::Gap(_) => {}
                Part::Arrow { glyph, cells } => self.arrow(out, x, *cells, glyph, colors.label),
                Part::Graph(graph) => match graph {
                    Graph::Cpu => self.sparkline(out, x, &stats.cpu, 100.0, colors),
                    Graph::Memory => self.sparkline(out, x, &stats.memory, 100.0, colors),
                    Graph::Battery => self.sparkline(out, x, &stats.battery, 100.0, colors),
                    Graph::Network => self.network_graph(out, x, stats, colors),
                },
                Part::Text { text, color, .. } => {
                    let color = color.unwrap_or(colors.value);
                    out.texts
                        .push(UiText::new(x.floor(), text_y, text.clone(), color).small());
                }
            }
            cell += part.cells();
        }
    }

    /// An arrow centered over `cells` cells from `x`. Arrows are small in
    /// the UI font, so they take the terminal font, on the text's baseline.
    fn arrow(&self, out: &mut Output, x: f32, cells: usize, arrow: &str, color: Rgb) {
        let width = cells as f32 * self.metrics.small.width as f32;
        let overhang = (self.metrics.cell.width as f32 - width) / 2.0;
        let baseline_shift = self.metrics.small.baseline as f32 - self.metrics.cell.baseline as f32;
        let y = self.top + self.padding + baseline_shift;
        out.texts
            .push(UiText::new((x - overhang).floor(), y, arrow, color));
    }

    /// Vertical extent of graphs: the text row, slightly inset.
    fn graph_box(&self) -> (f32, f32) {
        let inset = self.metrics.physical(2.0);
        let top = self.top + self.padding + inset;
        (top, self.metrics.small.height as f32 - 2.0 * inset)
    }

    /// Samples that fit into a graph.
    fn graph_samples(&self) -> usize {
        let width = GRAPH_CELLS as f32 * self.metrics.small.width as f32;
        ((width / self.stroke()) as usize).min(HISTORY)
    }

    fn track(&self, out: &mut Output, x: f32, colors: &Colors) {
        let (top, height) = self.graph_box();
        let width = GRAPH_CELLS as f32 * self.metrics.small.width as f32;
        let mut track = rect(x, top, width, height, colors.track);
        track.radius = self.metrics.physical(2.0);
        out.rects.push(track);
    }

    /// Bars growing up from the bottom, newest at the right edge.
    fn sparkline(&self, out: &mut Output, x: f32, history: &History, max: f32, colors: &Colors) {
        self.track(out, x, colors);
        let (top, height) = self.graph_box();
        let bottom = top + height;
        for (bx, value) in self.graph_bars(x, history) {
            let h = (value / max).clamp(0.0, 1.0) * height;
            if h > 0.0 {
                out.rects
                    .push(rect(bx, bottom - h, self.stroke(), h, colors.graph));
            }
        }
    }

    /// Download grows up from the middle, upload down, on a shared scale.
    fn network_graph(&self, out: &mut Output, x: f32, stats: &Stats, colors: &Colors) {
        self.track(out, x, colors);
        let n = self.graph_samples();
        let max = stats.down.max(n).max(stats.up.max(n)).max(MIN_NET_SCALE);
        let (top, height) = self.graph_box();
        let middle = (top + height / 2.0).round();
        let half = height / 2.0;
        for (bx, value) in self.graph_bars(x, &stats.down) {
            let h = (value / max).clamp(0.0, 1.0) * half;
            if h > 0.0 {
                out.rects
                    .push(rect(bx, middle - h, self.stroke(), h, colors.graph));
            }
        }
        for (bx, value) in self.graph_bars(x, &stats.up) {
            let h = (value / max).clamp(0.0, 1.0) * half;
            if h > 0.0 {
                out.rects
                    .push(rect(bx, middle, self.stroke(), h, colors.graph_alt));
            }
        }
    }

    /// Left edge and value of each bar, aligned to the graph's right edge.
    fn graph_bars<'a>(
        &self,
        x: f32,
        history: &'a History,
    ) -> impl Iterator<Item = (f32, f32)> + 'a {
        let n = self.graph_samples();
        let count = history.recent(n).count();
        let bar = self.stroke();
        let right = x + GRAPH_CELLS as f32 * self.metrics.small.width as f32;
        history
            .recent(n)
            .enumerate()
            .map(move |(i, value)| (right - (count - i) as f32 * bar, value))
    }

    fn stroke(&self) -> f32 {
        self.metrics.hairline()
    }

    /// Left edge, top edge and size of the square an icon is drawn in,
    /// centered in the icon cells.
    fn icon_box(&self, x: f32) -> (f32, f32, f32) {
        let (top, size) = self.graph_box();
        let width = ICON_CELLS as f32 * self.metrics.small.width as f32;
        ((x + (width - size) / 2.0).floor(), top, size)
    }

    /// A chip: an outlined square with a filled core and three pins per side.
    fn cpu_icon(&self, out: &mut Output, x: f32, colors: &Colors) {
        let st = self.stroke();
        let (x0, y0, size) = self.icon_box(x);
        let pin = (size * 0.2).round().max(st);
        let body = size - 2.0 * pin;
        let color = colors.label;
        out.rects
            .extend(outline(x0 + pin, y0 + pin, body, body, st, color));
        let core = (body * 0.4).round();
        let offset = ((body - core) / 2.0).round();
        out.rects.push(rect(
            x0 + pin + offset,
            y0 + pin + offset,
            core,
            core,
            color,
        ));
        for k in 1..=3 {
            let along = (pin + body * k as f32 / 4.0 - st / 2.0).round();
            out.rects.push(rect(x0 + along, y0, st, pin, color));
            out.rects
                .push(rect(x0 + along, y0 + size - pin, st, pin, color));
            out.rects.push(rect(x0, y0 + along, pin, st, color));
            out.rects
                .push(rect(x0 + size - pin, y0 + along, pin, st, color));
        }
    }

    /// A memory module: a wide board with chips and a row of contacts.
    fn memory_icon(&self, out: &mut Output, x: f32, colors: &Colors) {
        let st = self.stroke();
        let (_, y0, size) = self.icon_box(x);
        let width = ICON_CELLS as f32 * self.metrics.small.width as f32;
        let (x0, board_w) = (x.floor() + st, (width - 2.0 * st).floor());
        let board_top = y0 + (size * 0.15).round();
        let board_h = (size * 0.55).round();
        let color = colors.label;
        out.rects
            .extend(outline(x0, board_top, board_w, board_h, st, color));
        // Three chips on the board.
        let gap = 2.0 * st;
        let chip_w = ((board_w - 2.0 * st - 4.0 * gap) / 3.0).floor();
        let chip_h = board_h - 2.0 * st - 2.0 * gap;
        for k in 0..3 {
            let cx = x0 + st + gap + k as f32 * (chip_w + gap);
            out.rects
                .push(rect(cx, board_top + st + gap, chip_w, chip_h, color));
        }
        // Contacts below the board.
        let contacts_top = board_top + board_h;
        let contacts_h = (size * 0.2).round().max(st);
        let mut cx = x0 + gap;
        while cx + st <= x0 + board_w - gap {
            out.rects
                .push(rect(cx, contacts_top, st, contacts_h, color));
            cx += 2.0 * st;
        }
    }

    /// A small network: one node linked to two below it.
    fn network_icon(&self, out: &mut Output, x: f32, colors: &Colors) {
        let st = self.stroke();
        let (x0, y0, size) = self.icon_box(x);
        let node_w = (size * 0.4).round();
        let node_h = (size * 0.3).round();
        let color = colors.label;
        let center = (x0 + size / 2.0 - st / 2.0).round();
        out.rects.push(rect(
            (x0 + (size - node_w) / 2.0).round(),
            y0,
            node_w,
            node_h,
            color,
        ));
        let bottom_top = y0 + size - node_h;
        let bus_y = (y0 + size / 2.0 - st / 2.0).round();
        let left = x0 + (node_w / 2.0 - st / 2.0).round();
        let right = x0 + size - (node_w / 2.0 + st / 2.0).round();
        out.rects
            .push(rect(center, y0 + node_h, st, bus_y - y0 - node_h, color));
        out.rects
            .push(rect(left, bus_y, right - left + st, st, color));
        out.rects
            .push(rect(left, bus_y, st, bottom_top - bus_y, color));
        out.rects
            .push(rect(right, bus_y, st, bottom_top - bus_y, color));
        out.rects.push(rect(x0, bottom_top, node_w, node_h, color));
        out.rects
            .push(rect(x0 + size - node_w, bottom_top, node_w, node_h, color));
    }

    /// A clock face: a ring with hands at three o'clock.
    fn clock_icon(&self, out: &mut Output, x: f32, colors: &Colors) {
        let st = self.stroke();
        let (x0, y0, size) = self.icon_box(x);
        let color = colors.label;
        let circle = |x, y, size, color| UiRect {
            radius: size / 2.0,
            ..rect(x, y, size, size, color)
        };
        out.rects.push(circle(x0, y0, size, color));
        out.rects
            .push(circle(x0 + st, y0 + st, size - 2.0 * st, colors.background));
        let center = (size / 2.0 - st / 2.0).round();
        let hand = (size * 0.3).round();
        out.rects
            .push(rect(x0 + center, y0 + center - hand + st, st, hand, color));
        out.rects
            .push(rect(x0 + center, y0 + center, hand, st, color));
    }

    /// A menu: three lines below each other.
    fn menu_icon(&self, out: &mut Output, x: f32, colors: &Colors) {
        let st = self.stroke();
        let (x0, y0, size) = self.icon_box(x);
        let line = (st * 2.0).max(1.0);
        let inset = (size * 0.15).round();
        let step = ((size - 2.0 * inset - line) / 2.0).round();
        for k in 0..3 {
            out.rects.push(rect(
                x0 + inset,
                y0 + inset + k as f32 * step,
                size - 2.0 * inset,
                line,
                colors.label,
            ));
        }
    }

    /// A terminal window: an outline with a title bar and a cursor.
    fn shell_icon(&self, out: &mut Output, x: f32, colors: &Colors) {
        let st = self.stroke();
        let (x0, y0, size) = self.icon_box(x);
        let color = colors.label;
        out.rects.extend(outline(x0, y0, size, size, st, color));
        out.rects
            .push(rect(x0, y0, size, (size * 0.25).round().max(st), color));
        let cursor_w = (size * 0.3).round();
        let cursor_h = (st * 2.0).max(1.0);
        let inset = (size * 0.2).round();
        out.rects.push(rect(
            x0 + inset,
            y0 + size - inset - cursor_h,
            cursor_w,
            cursor_h,
            color,
        ));
    }

    /// An outlined battery with a knob on the right, filled to `level`,
    /// with a bolt over the fill while `charging`.
    fn battery_icon(&self, out: &mut Output, x: f32, level: f32, charging: bool, colors: &Colors) {
        let stroke = self.stroke();
        let cw = self.metrics.small.width as f32;
        let (top, height) = self.graph_box();
        let knob = self.metrics.physical(2.0).max(1.0);
        let body = ICON_CELLS as f32 * cw - knob - stroke;
        let color = colors.label;
        out.rects
            .extend(outline(x, top, body, height, stroke, color));
        let knob_height = (height / 3.0).round();
        out.rects.push(rect(
            x + body,
            (top + (height - knob_height) / 2.0).round(),
            knob,
            knob_height,
            color,
        ));
        // One (device-independent) pixel of air between outline and fill.
        let inner = 2.0 * stroke;
        let fill = ((body - 2.0 * inner) * level / 100.0).round();
        if fill > 0.0 {
            let fill_color = if charging {
                colors.graph_alt
            } else {
                colors.graph
            };
            out.rects.push(rect(
                x + inner,
                top + inner,
                fill,
                height - 2.0 * inner,
                fill_color,
            ));
        }
        if charging {
            // A stepped bolt: the upper half leans right, the lower left,
            // and the two overlap in the middle row.
            let inner_h = height - 2.0 * inner;
            let half = (inner_h / 2.0).round();
            let w = (body * 0.22).round().max(2.0 * stroke);
            let thick = (stroke * 2.0).max(1.0);
            let cx = (x + body / 2.0).round();
            let y0 = top + inner;
            out.rects.push(rect(cx, y0, thick, half, colors.label));
            out.rects.push(rect(
                cx - w + thick,
                y0 + half - thick,
                w,
                thick,
                colors.label,
            ));
            out.rects.push(rect(
                cx - w + thick,
                y0 + half,
                thick,
                inner_h - half,
                colors.label,
            ));
        }
    }
}

#[derive(Clone, Copy)]
struct Colors {
    background: Rgb,
    label: Rgb,
    value: Rgb,
    track: Rgb,
    graph: Rgb,
    graph_alt: Rgb,
    separator: Rgb,
    /// Behind an item shown as pressed.
    pressed: Rgb,
}

impl Colors {
    /// The colors of item `i` of `n` with its own hue, spread evenly
    /// around the color wheel from red. Light on a dark bar, dark on a
    /// light one.
    fn rainbow(&self, i: usize, n: usize) -> Self {
        let hue = 360.0 * i as f32 / n.max(1) as f32;
        let dark = luminance(self.background) < 0.5;
        let color = if dark {
            hsl(hue, 0.65, 0.70)
        } else {
            hsl(hue, 0.70, 0.38)
        };
        Self {
            label: color,
            value: color,
            graph: color,
            graph_alt: mix(self.background, color, 0.6),
            ..*self
        }
    }
}

struct Output {
    rects: Vec<UiRect>,
    texts: Vec<UiText>,
}

/// A color from hue (degrees), saturation and lightness (0.0 to 1.0).
fn hsl(hue: f32, saturation: f32, lightness: f32) -> Rgb {
    let chroma = (1.0 - (2.0 * lightness - 1.0).abs()) * saturation;
    let h = hue.rem_euclid(360.0) / 60.0;
    let x = chroma * (1.0 - (h % 2.0 - 1.0).abs());
    let (r, g, b) = match h as u32 {
        0 => (chroma, x, 0.0),
        1 => (x, chroma, 0.0),
        2 => (0.0, chroma, x),
        3 => (0.0, x, chroma),
        4 => (x, 0.0, chroma),
        _ => (chroma, 0.0, x),
    };
    let m = lightness - chroma / 2.0;
    let channel = |v: f32| ((v + m) * 255.0).round().clamp(0.0, 255.0) as u8;
    Rgb {
        r: channel(r),
        g: channel(g),
        b: channel(b),
    }
}

/// Left edges of the items among `pieces`, one per item. Items are a gap
/// apart; springs share the space that is left over evenly. Without
/// springs, the items fill from the left. If they don't fit, items are
/// dropped from the end, but the last one only when nothing else is left:
/// it keeps the left margin even if it is too wide.
fn layout(width: f32, margin: f32, gap: f32, pieces: &[Piece]) -> Vec<Option<f32>> {
    let widths: Vec<f32> = pieces
        .iter()
        .filter_map(|p| match p {
            Piece::Item(w) => Some(*w),
            Piece::Spring => None,
        })
        .collect();
    let mut keep = vec![true; widths.len()];
    let available = width - 2.0 * margin;
    let needed = |keep: &[bool]| {
        let (sum, count) = widths
            .iter()
            .zip(keep)
            .filter(|(_, k)| **k)
            .fold((0.0, 0usize), |(sum, n), (w, _)| (sum + w, n + 1));
        sum + gap * count.saturating_sub(1) as f32
    };
    while needed(&keep) > available {
        let droppable = widths.len().saturating_sub(1);
        match keep[..droppable].iter().rposition(|k| *k) {
            Some(i) => keep[i] = false,
            None => break,
        }
    }
    let springs = pieces.iter().filter(|p| **p == Piece::Spring).count();
    let spring = if springs == 0 {
        0.0
    } else {
        (available - needed(&keep)).max(0.0) / springs as f32
    };
    let mut x = margin;
    let mut placed = false;
    let mut keep = keep.into_iter();
    let mut out = Vec::with_capacity(widths.len());
    for piece in pieces {
        match *piece {
            Piece::Spring => x += spring,
            Piece::Item(w) => {
                if keep.next() == Some(true) {
                    if placed {
                        x += gap;
                    }
                    out.push(Some(x.round()));
                    x += w;
                    placed = true;
                } else {
                    out.push(None);
                }
            }
        }
    }
    out
}

/// A rate in at most four characters: `0K`, `0.5K`, `1.2K`, `34M`.
/// Anything under 0.1 K counts as nothing.
fn format_rate(bytes_per_sec: f64) -> String {
    const UNITS: [&str; 4] = ["K", "M", "G", "T"];
    if bytes_per_sec < 102.4 {
        return "0K".into();
    }
    let mut value = bytes_per_sec / 1024.0;
    let mut unit = 0;
    while value >= 999.5 && unit < UNITS.len() - 1 {
        value /= 1024.0;
        unit += 1;
    }
    if value < 9.95 {
        format!("{value:.1}{}", UNITS[unit])
    } else {
        format!("{value:.0}{}", UNITS[unit])
    }
}

/// Bytes as GiB in at most five characters: `8.1G`, `12.3G`, `128G`.
fn format_gib(bytes: u64) -> String {
    let gib = bytes as f64 / (1u64 << 30) as f64;
    if gib < 99.95 {
        format!("{gib:.1}G")
    } else {
        format!("{gib:.0}G")
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::style::{BLACK, WHITE, test_metrics::*};
    use crate::sysmon::{Battery, Memory, Throughput};
    use nuntio_config::arranged;

    use Piece::{Item, Spring};

    #[test]
    fn a_spring_pushes_the_items_after_it_to_the_right() {
        assert_eq!(
            layout(
                1000.0,
                10.0,
                20.0,
                &[Item(100.0), Item(200.0), Spring, Item(50.0)]
            ),
            [Some(10.0), Some(130.0), Some(940.0)]
        );
        assert_eq!(
            layout(1000.0, 10.0, 20.0, &[Spring, Item(50.0)]),
            [Some(940.0)]
        );
        assert_eq!(layout(1000.0, 10.0, 20.0, &[]), []);
        assert_eq!(layout(1000.0, 10.0, 20.0, &[Spring]), []);
    }

    #[test]
    fn without_springs_items_fill_from_the_left() {
        assert_eq!(
            layout(1000.0, 10.0, 20.0, &[Item(100.0), Item(50.0), Spring]),
            [Some(10.0), Some(130.0)]
        );
        assert_eq!(
            layout(1000.0, 10.0, 20.0, &[Item(100.0), Item(50.0)]),
            [Some(10.0), Some(130.0)]
        );
    }

    #[test]
    fn springs_share_the_free_space() {
        // 980px inside the margins, 100px taken: 880 between two springs.
        assert_eq!(
            layout(1000.0, 10.0, 20.0, &[Spring, Item(100.0), Spring]),
            [Some(450.0)]
        );
        // Two items at the edges, one centered: 980 - 3·100 - 2·20 = 640.
        assert_eq!(
            layout(
                1000.0,
                10.0,
                20.0,
                &[Item(100.0), Spring, Item(100.0), Spring, Item(100.0)]
            ),
            [Some(10.0), Some(450.0), Some(890.0)]
        );
    }

    #[test]
    fn items_before_the_last_are_dropped_when_narrow() {
        // 380px inside the margins: 50 + 50 + 200 + 100 and gaps are too
        // wide, the last two before the right edge have to go.
        assert_eq!(
            layout(
                400.0,
                10.0,
                20.0,
                &[Item(100.0), Item(200.0), Item(50.0), Spring, Item(50.0)]
            ),
            [Some(10.0), None, None, Some(340.0)]
        );
        // Dropped from the end of the list, even right of a spring.
        assert_eq!(
            layout(
                300.0,
                10.0,
                20.0,
                &[Item(100.0), Spring, Item(100.0), Item(100.0)]
            ),
            [Some(10.0), None, Some(190.0)]
        );
        // Too narrow for anything else; the last item keeps the margin.
        assert_eq!(
            layout(40.0, 10.0, 20.0, &[Item(10.0), Spring, Item(50.0)]),
            [None, Some(10.0)]
        );
    }

    #[test]
    fn history_keeps_the_newest_samples() {
        let mut history = History::default();
        for i in 0..HISTORY + 5 {
            history.push(i as f32);
        }
        assert_eq!(history.0.len(), HISTORY);
        assert_eq!(history.0.front(), Some(&5.0));
        assert_eq!(history.recent(2).collect::<Vec<_>>(), [63.0, 64.0]);
        assert_eq!(history.max(3), 64.0);
        assert_eq!(History::default().max(10), 0.0);
    }

    #[test]
    fn rates_and_sizes_fit_their_columns() {
        assert_eq!(format_rate(0.0), "0K");
        assert_eq!(format_rate(100.0), "0K");
        assert_eq!(format_rate(102.4), "0.1K");
        assert_eq!(format_rate(512.0), "0.5K");
        assert_eq!(format_rate(999.0), "1.0K");
        assert_eq!(format_rate(1000.0), "1.0K");
        assert_eq!(format_rate(30.0 * 1024.0), "30K");
        assert_eq!(format_rate(1.25 * 1024.0 * 1024.0), "1.2M");
        assert_eq!(format_rate(1023.9 * 1024.0), "1.0M");
        assert_eq!(format_gib(8_700_000_000), "8.1G");
        assert_eq!(format_gib(128 << 30), "128G");
    }

    #[test]
    fn battery_history_keeps_one_sample_per_minute() {
        let mut stats = Stats::default();
        for i in 0..2 * BATTERY_EVERY + 1 {
            stats.push(Sample {
                battery: Some(Battery {
                    level: i as f32,
                    plugged_in: false,
                }),
                ..Sample::default()
            });
        }
        let levels: Vec<f32> = stats.battery.recent(HISTORY).collect();
        assert_eq!(levels, [0.0, 60.0, 120.0]);
    }

    fn stats(battery: bool) -> Stats {
        let mut stats = Stats::default();
        stats.push(Sample {
            cpu: Some(50.0),
            memory: Some(Memory {
                used: 4 << 30,
                total: 16 << 30,
            }),
            network: Some(Throughput {
                down: 2048.0,
                up: 0.0,
            }),
            battery: battery.then_some(Battery {
                level: 80.0,
                plugged_in: true,
            }),
        });
        stats
    }

    #[test]
    fn missing_battery_is_left_out() {
        let items = arranged(&[StatusItem::Cpu, StatusItem::Battery, StatusItem::Datetime]);
        let bar = StatusBar::new(1000.0, 0.0, &items, &stats(false), "12:34", "", METRICS);
        let shown: Vec<_> = bar.slots.iter().map(|s| s.item).collect();
        assert_eq!(shown, [StatusItem::Cpu, StatusItem::Datetime]);
        // Icon, space and "12:34" (8 cells) sit at the right margin of one cell.
        assert_eq!(bar.slots[1].x, 1000.0 - 10.0 - 80.0);

        let bar = StatusBar::new(1000.0, 0.0, &items, &stats(true), "12:34", "", METRICS);
        assert_eq!(bar.slots.len(), 3);
    }

    #[test]
    fn update_shows_only_when_there_is_one_and_is_clickable() {
        let items = arranged(&[StatusItem::Update, StatusItem::Datetime]);
        let mut stats = stats(false);
        let bar = StatusBar::new(1000.0, 0.0, &items, &stats, "12:34", "", METRICS);
        assert_eq!(bar.item_at(20.0), None);

        stats.set_update(Some("0.1.6".into()));
        stats.clear();
        let bar = StatusBar::new(1000.0, 0.0, &items, &stats, "12:34", "", METRICS);
        // Icon, space and "0.1.6" (8 cells) after the one-cell margin.
        assert_eq!(bar.item_at(10.0), Some(StatusItem::Update));
        assert_eq!(bar.item_at(89.0), Some(StatusItem::Update));
        assert_eq!(bar.item_at(90.0), None);
        assert_eq!(bar.item_at(995.0 - 40.0), Some(StatusItem::Datetime));
        let palette = Palette::new(Rgb::default(), Rgb::default());
        let (_, texts) = bar.draw(&stats, &palette, false);
        assert!(texts.iter().any(|t| t.text == "0.1.6"));
    }

    #[test]
    fn actions_item_is_clickable_and_can_be_shown_pressed() {
        use StatusItem::{Actions, Cpu, Datetime};
        let palette = Palette::new(BLACK, WHITE);
        let stats = stats(false);
        let items = arranged(&[Actions, Cpu, Datetime]);
        let bar = StatusBar::new(1000.0, 0.0, &items, &stats, "12:34", "", METRICS);
        // Icon, space and "Actions" (10 cells) after the one-cell margin.
        assert_eq!(bar.item_bounds(Actions), Some((10.0, 100.0)));
        assert_eq!(bar.item_at(10.0), Some(Actions));
        assert_eq!(bar.item_at(109.0), Some(Actions));
        assert_eq!(bar.item_at(110.0), None);
        let (_, texts) = bar.draw(&stats, &palette, false);
        assert!(texts.iter().any(|t| t.text == "Actions"));

        // Pressed: a background one gap wider than the item, and only then.
        let pressed = mix(palette.bar, WHITE, 0.14);
        let backgrounds = |bar: &StatusBar| {
            let (rects, _) = bar.draw(&stats, &palette, false);
            rects
                .into_iter()
                .filter(|r| r.color == pressed)
                .collect::<Vec<_>>()
        };
        assert!(backgrounds(&bar).is_empty());
        let shown = bar.clone().with_active(Some(MenuKind::Actions));
        let rects = backgrounds(&shown);
        assert_eq!(rects.len(), 1);
        assert_eq!((rects[0].x, rects[0].width), (0.0, 120.0));
        // An item that isn't shown can't be pressed, nor a menu without one.
        assert!(backgrounds(&bar.clone().with_active(Some(MenuKind::Shells))).is_empty());
        assert!(backgrounds(&bar.clone().with_active(Some(MenuKind::Tabs))).is_empty());

        let items = arranged(&[Cpu, Datetime]);
        let bar = StatusBar::new(1000.0, 0.0, &items, &stats, "12:34", "", METRICS);
        assert_eq!(bar.item_bounds(Actions), None);
    }

    #[test]
    fn drawn_extent_matches_the_reserved_width() {
        use StatusItem::*;
        let mut stats = stats(true);
        stats.set_update(Some("0.1.6".into()));
        stats.set_agents(Some(("1 blocked".into(), Rgb { r: 200, g: 0, b: 0 })));
        let palette = Palette::new(BLACK, WHITE);
        let cw = METRICS.small.width as f32;
        for item in [
            Cpu, Memory, Network, Battery, Datetime, Actions, Shell, Update, Agents,
        ] {
            let bar = StatusBar::new(
                1000.0,
                0.0,
                &[item],
                &stats,
                "12:34",
                "PowerShell 7",
                METRICS,
            );
            let slot = &bar.slots[0];
            let end = slot.x + slot.width;
            let (rects, texts) = bar.draw(&stats, &palette, false);
            // The first rect is the bar's background.
            for r in &rects[1..] {
                assert!(r.x + r.width <= end, "{item:?}: {r:?} past {end}");
            }
            let right = |t: &UiText| t.x + t.text.width() as f32 * cw;
            for t in &texts {
                assert!(right(t) <= end, "{item:?}: {t:?} past {end}");
            }
            let last = texts.last().expect("a text");
            assert_eq!(right(last), end, "{item:?} ends with its text");
        }
    }

    #[test]
    fn clicks_map_to_actions() {
        use StatusItem::*;
        let cases = [
            (Actions, Some(Action::OpenActionsMenu)),
            (Shell, Some(Action::OpenShellMenu)),
            (Agents, Some(Action::OpenAgentsMenu)),
            (Update, Some(Action::OpenUpdateMenu)),
            (Cpu, None),
            (Memory, None),
            (Network, None),
            (Battery, None),
            (Datetime, None),
            (Spring, None),
        ];
        for (item, action) in cases {
            assert_eq!(click_action(item), action, "{item:?}");
        }
        let mut stats = stats(true);
        stats.set_update(Some("0.1.6".into()));
        stats.set_agents(Some(("1 blocked".into(), Rgb::default())));
        let items = [
            Cpu, Memory, Network, Battery, Datetime, Actions, Shell, Update, Agents,
        ];
        let bar = StatusBar::new(2000.0, 0.0, &items, &stats, "12:34", "sh", METRICS);
        assert_eq!(bar.slots.len(), items.len());
        for slot in &bar.slots {
            assert_eq!(bar.item_at(slot.x), Some(slot.item));
        }
    }

    #[test]
    fn shell_item_shows_the_shell_name() {
        use StatusItem::{Datetime, Shell};
        let stats = stats(false);
        let items = arranged(&[Shell, Datetime]);
        let bar = StatusBar::new(
            1000.0,
            0.0,
            &items,
            &stats,
            "12:34",
            "PowerShell 7",
            METRICS,
        );
        // Icon, space and "PowerShell 7" (15 cells) after the one-cell margin.
        assert_eq!(bar.item_bounds(Shell), Some((10.0, 150.0)));
        let (_, texts) = bar.draw(&stats, &Palette::new(BLACK, WHITE), false);
        assert!(texts.iter().any(|t| t.text == "PowerShell 7"));
    }

    #[test]
    fn draws_values_and_graphs_inside_the_bar() {
        let items = [
            StatusItem::Cpu,
            StatusItem::Memory,
            StatusItem::Network,
            StatusItem::Battery,
            StatusItem::Datetime,
        ];
        let stats = stats(true);
        let bar = StatusBar::new(
            1200.0,
            500.0,
            &arranged(&items),
            &stats,
            "12:34",
            "",
            METRICS,
        );
        assert_eq!(bar.height, 28.0);
        let palette = Palette::new(BLACK, WHITE);
        let (rects, texts) = bar.draw(&stats, &palette, false);
        let texts: Vec<&str> = texts.iter().map(|t| t.text.as_str()).collect();
        for expected in [" 50%", " 4.0G", "2.0K", "  0K", " 80%", "12:34"] {
            assert!(texts.contains(&expected), "{expected:?} in {texts:?}");
        }
        for r in &rects {
            assert!(r.y >= 500.0 && r.y + r.height <= 528.0, "{r:?}");
        }
        // Half-full CPU bar: half of the 16px graph box.
        assert!(rects.iter().any(|r| r.width == 1.0 && r.height == 8.0));
    }

    #[test]
    fn separators_only_between_neighbours() {
        use StatusItem::*;
        let palette = Palette::new(BLACK, WHITE);
        let separator = palette.separator;
        for rainbow in [false, true] {
            let count = |items: &[StatusItem]| {
                let stats = stats(false);
                let bar = StatusBar::new(1200.0, 0.0, items, &stats, "12:34", "", METRICS);
                let (rects, _) = bar.draw(&stats, &palette, rainbow);
                rects.iter().filter(|r| r.color == separator).count()
            };
            assert_eq!(count(&[Cpu, Memory, Spring, Datetime]), 1);
            assert_eq!(count(&[Cpu, Memory, Datetime]), 2);
            assert_eq!(count(&[Spring, Cpu, Spring, Datetime, Spring]), 0);
        }
    }

    #[test]
    fn hsl_hits_the_primaries() {
        let rgb = |r, g, b| Rgb { r, g, b };
        assert_eq!(hsl(0.0, 1.0, 0.5), rgb(255, 0, 0));
        assert_eq!(hsl(120.0, 1.0, 0.5), rgb(0, 255, 0));
        assert_eq!(hsl(240.0, 1.0, 0.5), rgb(0, 0, 255));
        assert_eq!(hsl(360.0, 1.0, 0.5), rgb(255, 0, 0));
        assert_eq!(hsl(60.0, 0.0, 1.0), rgb(255, 255, 255));
    }

    /// Colors of the value texts, left to right.
    fn value_colors(bg: Rgb, fg: Rgb, rainbow: bool) -> Vec<Rgb> {
        use StatusItem::*;
        let stats = stats(false);
        let items = [Cpu, Memory, Datetime];
        let bar = StatusBar::new(1200.0, 0.0, &items, &stats, "12:34", "", METRICS);
        let (_, texts) = bar.draw(&stats, &Palette::new(bg, fg), rainbow);
        texts.iter().map(|t| t.color).collect()
    }

    #[test]
    fn rainbow_gives_each_item_its_own_color() {
        let plain = value_colors(BLACK, WHITE, false);
        assert!(plain.windows(2).all(|w| w[0] == w[1]), "{plain:?}");
        let colors = value_colors(BLACK, WHITE, true);
        assert_eq!(colors.len(), 3);
        for (i, c) in colors.iter().enumerate() {
            assert_ne!(*c, plain[0]);
            assert!(!colors[..i].contains(c), "{colors:?}");
        }
        // Light on a dark bar, dark on a light one.
        let light = value_colors(WHITE, BLACK, true);
        for (dark_bar, light_bar) in colors.iter().zip(&light) {
            assert!(luminance(*dark_bar) > luminance(*light_bar));
        }
    }
}
