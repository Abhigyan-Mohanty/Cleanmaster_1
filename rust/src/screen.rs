//! A character grid that is compared with the previous one, so only changes are sent to the terminal.
use crossterm::{cursor, event, execute, terminal};
use std::fmt::Write as _;
use std::io::{self, Write};
use unicode_width::UnicodeWidthChar;

#[derive(Clone, Copy, PartialEq, Debug, Default)]
pub struct Style {
    /// 256-colour numbers; below 8 they are sent as the basic colours.
    pub fg: Option<u8>,
    pub bg: Option<u8>,
    pub bold: bool,
    pub reverse: bool,
    pub underline: bool,
}

impl Style {
    pub fn fg(c: u8) -> Style {
        Style { fg: Some(c), ..Style::default() }
    }
    pub fn bold(self) -> Style {
        Style { bold: true, ..self }
    }
    pub fn reverse(self) -> Style {
        Style { reverse: true, ..self }
    }
}

/// '\0' marks the right half of a wide character.
type Cell = (char, Style);
const BLANK: Cell = (' ', Style { fg: None, bg: None, bold: false, reverse: false, underline: false });

pub struct Grid {
    pub w: i32,
    pub h: i32,
    cells: Vec<Cell>,
}

impl Grid {
    pub fn new(w: i32, h: i32) -> Grid {
        Grid { w, h, cells: vec![BLANK; (w * h) as usize] }
    }

    /// Write text, cut off at the right edge (the last column stays free) and cleaned of control characters.
    pub fn put(&mut self, y: i32, x: i32, text: &str, style: Style) {
        self.put_max(y, x, text, style, self.w - 1);
    }

    /// The same, up to column `end`.
    pub fn put_max(&mut self, y: i32, mut x: i32, text: &str, style: Style, end: i32) {
        if y < 0 || y >= self.h || x < 0 {
            return;
        }
        for c in crate::engine::clean(text).chars() {
            let n = c.width().unwrap_or(0) as i32;
            if n == 0 {
                continue;
            }
            if x + n > end.min(self.w) {
                break;
            }
            let at = (y * self.w + x) as usize;
            self.cells[at] = (c, style);
            if n == 2 {
                self.cells[at + 1] = ('\0', style);
            }
            x += n;
        }
    }

    pub fn fill(&mut self, y: i32, x: i32, n: i32, style: Style) {
        self.put_max(y, x, &" ".repeat(n.max(0) as usize), style, x + n);
    }

    pub fn row(&self, y: i32) -> String {
        self.cells[(y * self.w) as usize..((y + 1) * self.w) as usize].iter().map(|c| c.0).filter(|c| *c != '\0').collect()
    }

    fn changes(&self, old: Option<&Grid>) -> String {
        let old = old.filter(|o| (o.w, o.h) == (self.w, self.h));
        let mut out = String::new();
        if old.is_none() {
            out.push_str("\x1b[0m\x1b[2J");
        }
        let mut style = None;
        for y in 0..self.h {
            let row = (y * self.w) as usize..((y + 1) * self.w) as usize;
            if old.is_some_and(|o| o.cells[row.clone()] == self.cells[row.clone()]) {
                continue;
            }
            let _ = write!(out, "\x1b[{};1H", y + 1); // whole lines: simple, and right for wide characters
            for &(c, s) in &self.cells[row] {
                if style != Some(s) {
                    out.push_str("\x1b[0");
                    for (on, code) in [(s.bold, ";1"), (s.underline, ";4"), (s.reverse, ";7")] {
                        if on {
                            out.push_str(code);
                        }
                    }
                    for (colour, basic, rich) in [(s.fg, 30, 38), (s.bg, 40, 48)] {
                        let _ = match colour {
                            Some(n) if n < 8 => write!(out, ";{}", basic + n as u32),
                            Some(n) => write!(out, ";{rich};5;{n}"),
                            None => Ok(()),
                        };
                    }
                    out.push('m');
                    style = Some(s);
                }
                if c != '\0' {
                    out.push(c);
                }
            }
        }
        if !out.is_empty() {
            out.push_str("\x1b[0m");
        }
        out
    }
}

/// The real terminal. Always put back in order, also after a panic.
pub struct Terminal {
    shown: Option<Grid>,
}

pub fn enter() -> io::Result<()> {
    terminal::enable_raw_mode()?;
    execute!(io::stdout(), terminal::EnterAlternateScreen, cursor::Hide)?;
    // clicks only; crossterm's own command would also report every movement
    io::stdout().write_all(b"\x1b[?1000h\x1b[?1006h")?;
    io::stdout().flush()
}

pub fn leave() {
    let _ = io::stdout().write_all(b"\x1b[?1006l\x1b[?1000l");
    let _ = execute!(io::stdout(), terminal::LeaveAlternateScreen, cursor::Show);
    let _ = terminal::disable_raw_mode();
}

impl Terminal {
    pub fn new() -> io::Result<Terminal> {
        let old = std::panic::take_hook();
        let main = std::thread::current().id();
        std::panic::set_hook(Box::new(move |info| {
            if std::thread::current().id() == main {
                leave();
                old(info);
            }
        }));
        enter()?;
        Ok(Terminal { shown: None })
    }
    pub fn size(&self) -> (i32, i32) {
        terminal::size().map_or((80, 24), |(w, h)| (w as i32, h as i32))
    }
    pub fn show(&mut self, g: Grid) -> io::Result<()> {
        let text = g.changes(self.shown.as_ref());
        self.shown = Some(g);
        io::stdout().write_all(text.as_bytes())?;
        io::stdout().flush()
    }
    /// Run something on the plain terminal.
    pub fn outside(&mut self, f: impl FnOnce()) -> io::Result<()> {
        leave();
        f();
        self.shown = None;
        while event::poll(std::time::Duration::ZERO)? {
            event::read()?;
        }
        enter()
    }
}

impl Drop for Terminal {
    fn drop(&mut self) {
        leave();
    }
}
