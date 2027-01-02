use super::{Control, Popup, View, diagnostics::Page, summary::Tone, usable};
use crossterm::event::KeyCode;
use ratatui::{
    Frame,
    layout::Rect,
    style::{Color, Style, Stylize},
    text::{Line, Span},
    widgets::{Block, Paragraph},
};

#[derive(Clone, Copy)]
pub(super) struct Palette {
    base: Style,
    selected: Style,
    pub(super) muted: Color,
    help: Style,
    pub(super) accent: Color,
    active: Color,
    warning: Color,
    paused: Color,
    error: Color,
    rule: Color,
}

fn luminance(r: u8, g: u8, b: u8) -> f64 {
    let channel = |v: u8| {
        let v = f64::from(v) / 255.;
        if v <= 0.04045 {
            v / 12.92
        } else {
            ((v + 0.055) / 1.055).powf(2.4)
        }
    };
    channel(r) * 0.2126 + channel(g) * 0.7152 + channel(b) * 0.0722
}

impl Palette {
    fn new(bg: Color) -> Self {
        use Color::Rgb;
        let base = Style::default().bg(bg);
        let Rgb(r, g, b) = bg else {
            // Terminal defaults and named ANSI colors have no known RGB value.
            // Let the terminal invert its own pair rather than assuming a dark theme.
            return Self {
                base,
                selected: base.reversed().bold(),
                muted: Color::Reset,
                help: base.dim(),
                accent: Color::Reset,
                active: Color::Reset,
                warning: Color::Reset,
                paused: Color::Reset,
                error: Color::Reset,
                rule: Color::Reset,
            };
        };
        let panel = luminance(r, g, b) + 0.05;
        let light = panel > 1.05 / 4.5;
        let readable = |r, g, b| {
            let text = luminance(r, g, b) + 0.05;
            text.max(panel) >= 4.5 * text.min(panel)
        };
        // Custom panel colors can fall between the two standard palettes.
        // Prefer plain black or white to a low-contrast semantic color.
        let ink = |dark: [u8; 3], pale: [u8; 3]| {
            let [r, g, b] = if light { pale } else { dark };
            if readable(r, g, b) {
                Rgb(r, g, b)
            } else if light {
                Rgb(0, 0, 0)
            } else {
                Rgb(255, 255, 255)
            }
        };
        let muted = ink([166, 173, 200], [91, 96, 120]);
        // Find the faintest readable blend between the footer and this panel.
        // An eight-bit blend takes at most eight contrast checks per frame.
        let mut help = muted;
        if let Rgb(red, green, blue) = muted {
            let (mut low, mut high) = (0_u16, 256);
            while high - low > 1 {
                let blend = low.midpoint(high);
                let mix = |a: u8, b: u8| {
                    ((u16::from(a) * (256 - blend) + u16::from(b) * blend) / 256) as u8
                };
                let (x, y, z) = (mix(red, r), mix(green, g), mix(blue, b));
                if readable(x, y, z) {
                    low = blend;
                    help = Rgb(x, y, z);
                } else {
                    high = blend;
                }
            }
        }
        let accent = ink([137, 180, 250], [30, 81, 179]);
        let selection = if light {
            Rgb(255, 255, 255)
        } else {
            Rgb(17, 17, 27)
        };
        Self {
            base: base.fg(ink([205, 214, 244], [49, 52, 70])),
            selected: Style::default().fg(selection).bg(accent).bold(),
            muted,
            help: base.fg(help),
            accent,
            active: ink([166, 227, 161], [32, 108, 59]),
            warning: ink([250, 179, 135], [149, 56, 20]),
            paused: ink([249, 226, 175], [129, 83, 0]),
            error: ink([243, 139, 168], [172, 23, 54]),
            rule: if light {
                Rgb(184, 189, 207)
            } else {
                Rgb(69, 71, 90)
            },
        }
    }
    fn status(&self, tone: Tone) -> Color {
        match tone {
            Tone::Active => self.active,
            Tone::Normal => self.muted,
            Tone::Waiting => self.accent,
            Tone::Warning | Tone::Unknown => self.warning,
            Tone::Paused => self.paused,
            Tone::Error => self.error,
        }
    }
    fn explanation(&self, tone: Tone) -> Style {
        match tone {
            Tone::Warning => self.base.fg(self.warning),
            _ => self.help,
        }
    }
}

const PAD: u16 = 2;
const MAIN_HEADER_ROWS: u16 = 3;
const VALUE_WIDTH: u16 = 16;

fn main_top(height: u16) -> u16 {
    // At minimum height the last menu item needs this row to clear warnings.
    u16::from(height > 10)
}

fn main_menu_top(height: u16) -> u16 {
    main_top(height) + MAIN_HEADER_ROWS + u16::from(height >= 12)
}

fn setting_row(control: Control, height: u16) -> u16 {
    let top = if height >= 12 { 1 } else { 0 };
    top + if control == Control::Method { 3 } else { 0 }
}

// The same labels and cell positions drive rendering and pointer input.
struct Hint {
    x: u16,
    key: &'static str,
    label: &'static str,
    action: KeyCode,
}
impl Hint {
    fn width(&self) -> u16 {
        (Span::raw(self.key).width() + 1 + self.label.len()) as u16
    }
}
fn footer(view: View, editable: bool, page: Page, selectable: bool, width: u16) -> Vec<Hint> {
    use KeyCode::*;
    let mut hints = Vec::new();
    let mut x = PAD;
    let gap = if width >= 60 { 4 } else { 2 };
    let mut add = |key, label, action| {
        let hint = Hint {
            x,
            key,
            label,
            action,
        };
        x += hint.width() + gap;
        hints.push(hint);
    };
    match view {
        View::Main => {
            add("↑↓", "Move", Down);
            add("Enter", "Select", Enter);
        }
        View::Settings => {
            add("d", "Diagnostics", Char('d'));
            if editable {
                if cfg!(target_os = "linux") {
                    add("↑↓", "Move", Down);
                }
                add("←→", "Adjust", Right);
            }
        }
        View::Diagnostics => {
            add("←→", "Switch tab", Right);
            if selectable {
                let label = match page {
                    Page::Agents => "Agent",
                    Page::Servers => "Server",
                    _ => "Issue",
                };
                add("↑↓", label, Down);
            }
        }
    }
    let mut back = Hint {
        x: 0,
        key: "Esc",
        label: if view == View::Main { "Close" } else { "Back" },
        action: Esc,
    };
    back.x = width - PAD - back.width();
    if view == View::Diagnostics || (view == View::Settings && width >= 70) {
        let close = Hint {
            x: width - PAD - 7,
            key: "q",
            label: "Close",
            action: Char('q'),
        };
        back.x = close.x - gap - back.width();
        hints.push(close);
    }
    hints.push(back);
    hints
}

// The tab row and selector stay independent of warnings and live text.
const TAB_ROW: u16 = 1;
const DIVIDER: u16 = TAB_ROW + 1;

struct Selector {
    label: String,
    left: u16,
    right: u16,
    y: u16,
    padded: bool,
}
impl Selector {
    fn new(label: Option<String>, page: Page, width: u16, height: u16) -> Option<Self> {
        let label = label?;
        let padded = page == Page::Agents && height >= 14;
        let span = label.len() as u16 + 6;
        let left = (width - span) / 2;
        Some(Self {
            label,
            left,
            right: left + span - 1,
            y: if height < 14 {
                DIVIDER
            } else {
                DIVIDER + 1 + u16::from(padded)
            },
            padded,
        })
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Hit {
    Key(Option<Control>, KeyCode),
    Tab(Page),
}

impl Popup {
    fn tabs(&self, width: u16) -> [(u16, Page, String); 4] {
        // Fixed slots keep the pointer targets stable as either count changes.
        let compact = width < 72;
        let mut working = self.working_count();
        let mut servers = self
            .status
            .observation
            .servers_tracked
            .map(|n| n.to_string());
        // Never clip a large count into a smaller, apparently exact number.
        let limit = if compact { 4 } else { 5 };
        for count in std::iter::once(&mut working).chain(servers.iter_mut()) {
            if count.len() > limit {
                *count = format!("{}+", "9".repeat(limit - 1));
            }
        }
        let suffix = servers.map(|n| format!(" ({n})")).unwrap_or_default();
        if compact {
            return [
                (PAD, Page::Overview, "Overview".into()),
                (11, Page::Agents, format!("Working ({working})")),
                (26, Page::Details, "Details".into()),
                (34, Page::Servers, format!("Servers{suffix}")),
            ];
        }
        [
            (PAD, Page::Overview, " Overview ".into()),
            (14, Page::Agents, format!(" Working agents ({working}) ")),
            (38, Page::Details, " Details ".into()),
            (48, Page::Servers, format!(" Herdr servers{suffix} ")),
        ]
    }

    fn hints(&self, width: u16) -> Vec<Hint> {
        footer(
            self.view,
            self.status.available && self.details.is_some(),
            self.diagnostic.page,
            self.selector().is_some(),
            width,
        )
    }

    pub(super) fn hit(&self, width: u16, height: u16, x: u16, y: u16) -> Option<Hit> {
        use KeyCode::*;
        if y == height - 1 {
            for h in self.hints(width) {
                if (h.x..h.x + h.width()).contains(&x) {
                    let key = match h.action {
                        Right if x == h.x => Left,
                        Down if x == h.x => Up,
                        // A direction label doesn't specify which arrow to press.
                        Right | Down if x > h.x + 1 => return None,
                        other => other,
                    };
                    return Some(Hit::Key(None, key));
                }
            }
        }
        if !(PAD..width - PAD).contains(&x) {
            return None;
        }
        match self.view {
            View::Diagnostics => {
                if y == TAB_ROW {
                    let (_, target, _) =
                        self.tabs(width).into_iter().find(|(start, _, label)| {
                            (*start..*start + label.len() as u16).contains(&x)
                        })?;
                    return (target != self.diagnostic.page).then_some(Hit::Tab(target));
                }
                let selector = Selector::new(self.selector(), self.diagnostic.page, width, height)?;
                if y != selector.y {
                    return None;
                }
                let key = if x.abs_diff(selector.left) <= 1 {
                    Up
                } else if x.abs_diff(selector.right) <= 1 {
                    Down
                } else {
                    return None;
                };
                Some(Hit::Key(None, key))
            }
            View::Main => {
                let index = y.checked_sub(main_menu_top(height))?;
                let control = *self.controls().get(usize::from(index))?;
                Some(Hit::Key(Some(control), Enter))
            }
            View::Settings if self.status.available && self.details.is_some() => {
                let control = *self
                    .controls()
                    .iter()
                    .find(|&&c| setting_row(c, height) == y)?;
                let end = width - PAD;
                let start = end - VALUE_WIDTH;
                let key = if x >= end - 3 {
                    Right
                } else if (start..start + 3).contains(&x) {
                    Left
                } else {
                    Null
                };
                Some(Hit::Key(Some(control), key))
            }
            _ => None,
        }
    }
}

struct Panel {
    width: u16,
    height: u16,
    colors: Palette,
}
impl Panel {
    fn new(frame: &mut Frame, bg: Color) -> Self {
        let area = frame.area();
        let colors = Palette::new(bg);
        frame.render_widget(Block::default().style(colors.base), area);
        Self {
            width: area.width,
            height: area.height,
            colors,
        }
    }
    fn row(&self, y: u16) -> Rect {
        Rect::new(PAD, y, self.width - 2 * PAD, 1)
    }
    fn line<'a>(&self, f: &mut Frame, y: u16, line: impl Into<Line<'a>>) {
        f.render_widget(line.into(), self.row(y));
    }
    fn rule(&self, f: &mut Frame, y: u16) {
        self.line(
            f,
            y,
            Line::raw("─".repeat(self.row(y).width as usize)).fg(self.colors.rule),
        );
    }
    fn footer(&self, f: &mut Frame, p: &Popup) {
        for hint in p.hints(self.width) {
            let rect = Rect::new(hint.x, self.height - 1, hint.width(), 1);
            f.render_widget(
                Line::from(vec![
                    Span::raw(hint.key).fg(self.colors.accent).bold(),
                    Span::raw(format!(" {}", hint.label)).fg(self.colors.muted),
                ]),
                rect,
            );
        }
    }
    fn option(&self, f: &mut Frame, y: u16, selected: bool, label: &str, value: &str) {
        let rect = self.row(y);
        let marker = if selected { "▸" } else { " " };
        let style = if selected {
            self.colors.selected
        } else {
            self.colors.base
        };
        f.render_widget(
            Paragraph::new(format!(" {marker} {label}")).style(style),
            rect,
        );
        let value_style = if selected {
            style
        } else {
            style.fg(self.colors.accent).bold()
        };
        // A Line's style applies to its entire rectangle, not just the glyphs.
        // Style a Span so a right-aligned shortcut cannot recolor the label.
        f.render_widget(
            Line::from(Span::styled(value, value_style)).right_aligned(),
            rect,
        );
    }
    fn main(
        &self,
        f: &mut Frame,
        p: &Popup,
        spinner: Span<'static>,
        elapsed_ms: u128,
        since_sample_ms: u64,
    ) {
        let state = p.prevention(since_sample_ms);
        let color = self.colors.status(state.tone);
        let dot = match state.tone {
            Tone::Normal => Span::raw(" ○ ").fg(color),
            Tone::Waiting | Tone::Unknown => Span::raw(" ● ").fg(self.colors.muted),
            _ => Span::raw(" ● ").fg(color),
        };
        // The menu and warnings already use every other row at 50×10.
        // Shorten the labels, never the state or a lower-bound work count.
        let mut work = p.work_summary();
        let width = self.row(0).width as usize;
        // Reserve room for DECLINED and the unknown-activity message even
        // when the current state is shorter, so the label stays put.
        let mut label = if width >= 58 {
            "Sleep prevention: "
        } else {
            "Prevention: "
        };
        if label.len() + state.token.len() + work.len() + 7 > width {
            let o = &p.status.observation;
            work = match o.working_agents_observed {
                Some(n) if n > 0 => format!("{}{n} working", if o.complete { "" } else { "≥" }),
                _ => "Activity unknown".into(),
            };
            if label.len() + state.token.len() + Span::raw(&work).width() + 7 > width {
                label = "";
            }
        }
        let top = main_top(self.height);
        self.line(
            f,
            top,
            Line::from(vec![
                dot,
                Span::raw(label),
                Span::raw(state.token).fg(color).bold(),
            ]),
        );
        self.line(
            f,
            top,
            Line::from(vec![
                spinner,
                Span::raw(format!("{work} ")).fg(self.colors.muted),
            ])
            .right_aligned(),
        );
        let dots = if matches!(state.tone, Tone::Waiting) {
            [".  ", ".. ", "..."][(elapsed_ms / 400 % 3) as usize]
        } else {
            ""
        };
        let style = self.colors.explanation(state.tone);
        self.line(
            f,
            top + 1,
            Line::raw(format!("   {}{dots}", state.detail)).style(style),
        );
        self.rule(f, top + 2);
        for (n, control) in p.controls().iter().enumerate() {
            let (label, shortcut) = match control {
                Control::Start => ("Start monitoring", ""),
                Control::Pause if p.paused() => ("Resume sleep prevention", "p  "),
                Control::Pause => ("Pause sleep prevention", "p  "),
                Control::Settings => ("Settings", "s  "),
                Control::Diagnostics => ("Diagnostics", "d  "),
                _ => unreachable!(),
            };
            self.option(
                f,
                main_menu_top(self.height) + n as u16,
                p.focus == *control,
                label,
                shortcut,
            );
        }
    }
    fn settings(&self, f: &mut Frame, p: &Popup) {
        let Some(details) = p.details.as_ref().filter(|_| p.status.available) else {
            if p.status.available {
                self.line(f, 1, "Reading settings…");
            } else {
                self.line(f, 1, Line::raw("Settings unavailable").bold());
                self.line(
                    f,
                    3,
                    Line::raw("Go back and select Start monitoring.").style(self.colors.help),
                );
            }
            return;
        };
        let config = &details.config;
        for &control in p.controls() {
            let (label, value, description) = match control {
                Control::Delay => {
                    let secs = config.release_delay_secs;
                    let less = if secs > 0 { "‹" } else { " " };
                    let more = if secs < 60 { "›" } else { " " };
                    (
                        "Release delay",
                        format!(" {less} {:^10} {more} ", format!("{secs}s")),
                        "Keep preventing sleep for 0–60s after work.",
                    )
                }
                Control::Method => {
                    let (method, detail) = match config.linux.backend.as_str() {
                        "auto" => ("Auto", "Use the method for your desktop."),
                        "gnome" => ("GNOME", "Use the GNOME session manager."),
                        "kde" => ("KDE", "Use KDE PowerDevil."),
                        "hypridle" => ("Hypridle", "Use logind with Hypridle."),
                        _ => ("Unknown", "Check the settings file."),
                    };
                    ("Linux method", format!(" ‹ {method:^10} › "), detail)
                }
                _ => unreachable!(),
            };
            let y = setting_row(control, self.height);
            self.option(f, y, p.focus == control, label, &value);
            self.line(
                f,
                y + 1,
                Line::raw(format!("   {description}")).style(self.colors.help),
            );
        }
    }
    fn feedback(&self, f: &mut Frame, p: &Popup, warnings: &[&str]) {
        let bottom = self.height - 2;
        if warnings.len() < 3 {
            self.rule(f, bottom);
        }
        if warnings.is_empty() {
            let help = match p.view {
                View::Settings if p.status.available && p.details.is_some() => {
                    "Changes are saved automatically."
                }
                View::Main
                    if p.focus == Control::Pause
                        && !p.paused()
                        && p.status.inhibition.reason == "no_work" =>
                {
                    "Starts automatically when an agent works."
                }
                View::Main if p.focus == Control::Pause && !p.paused() => {
                    "Pausing does not stop your agents."
                }
                View::Main if p.focus == Control::Pause => {
                    "Agents are still monitored while paused."
                }
                View::Main if p.focus == Control::Settings => {
                    "Shared by sessions in this configuration."
                }
                View::Main if p.focus == Control::Diagnostics => {
                    "View sleep requests and Herdr connections."
                }
                _ => "",
            };
            self.line(
                f,
                bottom - 1,
                Line::raw(format!(" {help}")).style(self.colors.help),
            );
        } else {
            let top = bottom - warnings.len().min(2) as u16;
            for (index, warning) in warnings.iter().enumerate() {
                self.line(
                    f,
                    top + index as u16,
                    Line::raw(format!("! {warning}"))
                        .fg(self.colors.warning)
                        .bold(),
                );
            }
        }
    }
    fn diagnostics(
        &self,
        f: &mut Frame,
        p: &Popup,
        appearance: &str,
        warnings: &[&str],
        spinner: Span<'static>,
    ) {
        for (x, page, title) in p.tabs(self.width) {
            let style = if page == p.diagnostic.page {
                self.colors.selected
            } else {
                self.colors.base
            };
            let width = (title.len() as u16).min(self.width - x - PAD);
            f.render_widget(
                Paragraph::new(title).style(style),
                Rect::new(x, TAB_ROW, width, 1),
            );
        }
        self.rule(f, DIVIDER);
        let end = self.height - 3 - warnings.len() as u16;
        let mut start = DIVIDER + 1;
        // A minimum-height Overview with three warnings has just one body row.
        if end == start + 1 && p.diagnostic.page == Page::Overview {
            self.line(
                f,
                DIVIDER,
                Line::from(vec![
                    spinner.clone(),
                    Span::styled(format!("{} ", p.work_summary()), self.colors.base),
                ])
                .centered(),
            );
        }
        if let Some(selector) =
            Selector::new(p.selector(), p.diagnostic.page, self.width, self.height)
        {
            let arrow = |s| Span::raw(s).fg(self.colors.accent).bold();
            let line = Line::from(vec![
                arrow("↑"),
                Span::styled(format!("  {}  ", selector.label), self.colors.base),
                arrow("↓"),
            ]);
            f.render_widget(
                line,
                Rect::new(
                    selector.left,
                    selector.y,
                    selector.right - selector.left + 1,
                    1,
                ),
            );
            start = selector.y + 1;
            if selector.padded || end - start >= 14 {
                start += 1;
            }
        } else if end - start >= 14 {
            // Leave room for the full overview even with both countdowns.
            start += 1;
        }
        let rows = super::diagnostics::rows(
            p,
            self.row(0).width,
            end - start,
            appearance,
            (self.colors.accent, self.colors.muted),
            |tone| self.colors.status(tone),
            spinner,
        );
        for (y, row) in (start..end).zip(rows) {
            self.line(f, y, row);
        }
        for (i, warning) in warnings.iter().enumerate() {
            self.line(
                f,
                end + i as u16,
                Line::raw(format!("! {warning}"))
                    .fg(self.colors.warning)
                    .bold(),
            );
        }
        self.rule(f, self.height - 2);
    }
}

pub(super) fn starting(f: &mut Frame, background: Color) {
    let panel = Panel::new(f, background);
    f.render_widget(
        Paragraph::new("Starting monitor…")
            .fg(panel.colors.accent)
            .centered(),
        Rect::new(0, panel.height / 2, panel.width, 1),
    );
}

/// Draw a still snapshot at the start of the animation.
pub fn draw(f: &mut Frame, popup: &Popup, background: (Color, &str)) {
    draw_at(f, popup, background, 0, 0);
}

// Use elapsed time, not redraw count: input can cause extra frames and IPC can stall one.
fn work_marker(popup: &Popup, elapsed_ms: u128) -> &'static str {
    const FRAMES: [&str; 10] = ["⠋ ", "⠙ ", "⠹ ", "⠸ ", "⠼ ", "⠴ ", "⠦ ", "⠧ ", "⠇ ", "⠏ "];
    if popup.status.available
        && popup
            .status
            .observation
            .working_agents_observed
            .is_some_and(|n| n > 0)
    {
        FRAMES[(elapsed_ms / 100 % FRAMES.len() as u128) as usize]
    } else {
        "  "
    }
}

#[cfg(test)]
#[test]
fn spinner_advances_on_elapsed_time_not_redraws() {
    let mut popup = Popup::default();
    popup.status.available = true;
    popup.status.observation.working_agents_observed = Some(1);
    let frames: String = (0..10)
        .map(|n| work_marker(&popup, n * 100).trim())
        .collect();
    assert_eq!(frames, "⠋⠙⠹⠸⠼⠴⠦⠧⠇⠏");
    assert_eq!(work_marker(&popup, 99), work_marker(&popup, 1000));
    assert_eq!(work_marker(&popup, 1750), "⠧ ");
}

#[cfg(test)]
#[test]
fn waiting_dots_use_elapsed_time_and_leave_the_header_in_place() {
    use ratatui::{Terminal, backend::TestBackend};
    let mut popup = Popup::default();
    popup.status.available = true;
    popup.status.inhibition.request_state = "pending".into();
    let mut terminal = Terminal::new(TestBackend::new(50, 10)).unwrap();
    for (ms, dots) in [(0, "."), (399, "."), (400, ".."), (800, "..."), (1200, ".")] {
        terminal
            .draw(|frame| draw_at(frame, &popup, (Color::Reset, ""), ms, 0))
            .unwrap();
        let row = |y: usize| {
            terminal.backend().buffer().content[y * 50..(y + 1) * 50]
                .iter()
                .map(|c| c.symbol())
                .collect::<String>()
        };
        assert!(row(0).starts_with("   ● Prevention: PENDING"));
        assert_eq!(
            row(1).trim_end(),
            format!("     Waiting for approval{dots}")
        );
    }
}

pub(super) fn draw_at(
    f: &mut Frame,
    popup: &Popup,
    (background, appearance): (Color, &str),
    elapsed_ms: u128,
    since_sample_ms: u64,
) {
    let panel = Panel::new(f, background);
    if !usable(panel.width, panel.height) {
        let warning = if popup.unsaved() {
            "Pause not saved\n"
        } else {
            ""
        };
        let escape = if popup.view == View::Main {
            "close"
        } else {
            "back"
        };
        f.render_widget(
            Paragraph::new(format!(
                "{warning}Resize to 50x10\nEsc: {escape} · q: close"
            )),
            f.area(),
        );
        return;
    }
    let warnings = popup.warning_rows();
    let spinner = Span::raw(work_marker(popup, elapsed_ms)).fg(panel.colors.accent);
    match popup.view {
        View::Main => panel.main(f, popup, spinner, elapsed_ms, since_sample_ms),
        View::Settings => panel.settings(f, popup),
        View::Diagnostics => panel.diagnostics(f, popup, appearance, &warnings, spinner),
    }
    if popup.view != View::Diagnostics {
        panel.feedback(f, popup, &warnings);
    }
    panel.footer(f, popup);
}
