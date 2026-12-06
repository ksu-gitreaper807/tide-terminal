use alacritty_terminal::{
    Term,
    event::{Event, EventListener},
    grid::{Dimensions, Scroll},
    index::{Column, Line, Point, Side},
    selection::{Selection, SelectionRange, SelectionType},
    term::{self, TermMode, cell::Flags},
    vte::ansi::{Color, NamedColor},
};
use crossbeam_channel::{Receiver, Sender, bounded};

#[derive(Clone)]
pub struct Listener(Sender<Event>);
impl EventListener for Listener {
    fn send_event(&self, event: Event) {
        let _ = self.0.try_send(event);
    }
}
pub struct Size {
    pub rows: usize,
    pub cols: usize,
}
impl Dimensions for Size {
    fn total_lines(&self) -> usize {
        self.rows
    }
    fn screen_lines(&self) -> usize {
        self.rows
    }
    fn columns(&self) -> usize {
        self.cols
    }
}

pub type Core = Term<Listener>;
pub fn create(rows: usize, cols: usize) -> (Core, Receiver<Event>) {
    create_with_history(rows, cols, 10_000)
}
pub fn create_with_history(
    rows: usize,
    cols: usize,
    history_lines: usize,
) -> (Core, Receiver<Event>) {
    let (tx, rx) = bounded(128);
    (
        Term::new(
            term::Config {
                scrolling_history: history_lines.min(1_000_000),
                osc52: term::Osc52::Disabled,
                // Unicode whitespace; punctuation stays part of a double-clicked word.
                semantic_escape_chars: "\t\n\u{b}\u{c}\r \u{85}\u{a0}\u{1680}\u{2000}\u{2001}\u{2002}\u{2003}\u{2004}\u{2005}\u{2006}\u{2007}\u{2008}\u{2009}\u{200a}\u{2028}\u{2029}\u{202f}\u{205f}\u{3000}".into(),
                ..Default::default()
            },
            &Size { rows, cols },
            Listener(tx),
        ),
        rx,
    )
}

#[derive(Clone, Debug)]
pub struct Cell {
    pub row: usize,
    pub col: usize,
    pub text: String,
    pub fg: [u8; 3],
    pub bg: Option<[u8; 3]>,
    pub wide: bool,
    pub underline: bool,
    pub strike: bool,
}
#[derive(Clone, Debug)]
pub struct View {
    pub rows: usize,
    pub cols: usize,
    pub cells: Vec<Cell>,
    pub cursor: (i32, usize),
    pub cursor_age: std::time::Duration,
    pub cursor_shape: alacritty_terminal::vte::ansi::CursorShape,
    pub mode: TermMode,
    pub offset: usize,
    pub selection: Option<SelectionRange>,
}

pub const PALETTE: [[u8; 3]; 16] = [
    [24, 29, 38],
    [236, 118, 125],
    [158, 206, 143],
    [234, 204, 139],
    [129, 169, 226],
    [186, 154, 224],
    [114, 203, 198],
    [213, 220, 229],
    [100, 114, 133],
    [245, 146, 150],
    [183, 223, 165],
    [245, 217, 159],
    [157, 191, 237],
    [204, 177, 237],
    [146, 220, 214],
    [241, 245, 249],
];
pub fn color(c: Color) -> [u8; 3] {
    match c {
        Color::Spec(c) => [c.r, c.g, c.b],
        Color::Named(NamedColor::Background) => [15, 20, 28],
        Color::Named(NamedColor::Foreground | NamedColor::BrightForeground) => [213, 220, 229],
        Color::Named(NamedColor::Cursor) => [114, 203, 198],
        Color::Named(n) => {
            let i = n as usize;
            if i < 16 {
                PALETTE[i]
            } else if (259..267).contains(&i) {
                PALETTE[i - 259].map(|c| (c as f32 * 0.65) as u8)
            } else {
                [145, 156, 172]
            }
        }
        Color::Indexed(i) if i < 16 => PALETTE[i as usize],
        Color::Indexed(i) if i >= 232 => {
            let c = 8 + (i - 232) * 10;
            [c, c, c]
        }
        Color::Indexed(i) => {
            let n = i - 16;
            let step = |c: u8| if c == 0 { 0 } else { 55 + c * 40 };
            [step(n / 36), step(n / 6 % 6), step(n % 6)]
        }
    }
}
pub fn snapshot(term: &Core) -> View {
    snapshot_with_colors(term, [213, 220, 229], [15, 20, 28])
}
pub fn snapshot_with_colors(term: &Core, foreground: [u8; 3], background: [u8; 3]) -> View {
    let resolve = |value| match value {
        Color::Named(NamedColor::Foreground | NamedColor::BrightForeground) => foreground,
        Color::Named(NamedColor::Background) => background,
        _ => color(value),
    };
    let offset = term.grid().display_offset();
    let mut cells = Vec::new();
    for cell in term.grid().display_iter() {
        let row = cell.point.line.0 + offset as i32;
        if row < 0 || row >= term.screen_lines() as i32 {
            continue;
        }
        if cell
            .flags
            .intersects(Flags::WIDE_CHAR_SPACER | Flags::LEADING_WIDE_CHAR_SPACER)
        {
            continue;
        }
        let mut fg = resolve(cell.fg);
        let mut bg = if cell.bg == Color::Named(NamedColor::Background) {
            None
        } else {
            Some(resolve(cell.bg))
        };
        if cell.flags.contains(Flags::INVERSE) {
            let old = fg;
            fg = bg.unwrap_or(background);
            bg = Some(old);
        }
        if cell.flags.contains(Flags::DIM) {
            fg = fg.map(|c| (c as f32 * 0.65) as u8);
        }
        // Alacritty retains tab markers for text selection. They occupy blank cells on
        // screen; handing a literal tab to the glyph renderer makes spacing depend on
        // how the PTY read happened to be split.
        let mut text = if cell.c == '\t' { ' ' } else { cell.c }.to_string();
        if let Some(chars) = cell.zerowidth() {
            text.extend(chars);
        }
        if cell.flags.contains(Flags::HIDDEN) {
            text = " ".into();
        }
        if cell.c != ' '
            || bg.is_some()
            || cell
                .flags
                .intersects(Flags::ALL_UNDERLINES | Flags::STRIKEOUT)
        {
            cells.push(Cell {
                row: row as usize,
                col: cell.point.column.0,
                text,
                fg,
                bg,
                wide: cell.flags.contains(Flags::WIDE_CHAR),
                underline: cell.flags.intersects(Flags::ALL_UNDERLINES),
                strike: cell.flags.contains(Flags::STRIKEOUT),
            });
        }
    }
    let cursor = term.grid().cursor.point;
    View {
        rows: term.screen_lines(),
        cols: term.columns(),
        cells,
        cursor: (cursor.line.0 + offset as i32, cursor.column.0),
        cursor_age: std::time::Duration::ZERO,
        cursor_shape: term.cursor_style().shape,
        mode: *term.mode(),
        offset,
        selection: term.selection.as_ref().and_then(|s| s.to_range(term)),
    }
}
pub fn scroll(term: &mut Core, delta: i32) {
    term.scroll_display(Scroll::Delta(delta));
}
fn selection_point(term: &Core, visible: (usize, usize)) -> Point {
    Point::new(
        Line(visible.0.min(term.screen_lines() - 1) as i32 - term.grid().display_offset() as i32),
        Column(visible.1.min(term.columns() - 1)),
    )
}
/// Anchor to the grid's retained content rather than to a viewport row.
pub fn begin_selection(term: &mut Core, visible: (usize, usize)) {
    let mut selection = Selection::new(
        SelectionType::Simple,
        selection_point(term, visible),
        Side::Left,
    );
    selection.include_all();
    term.selection = Some(selection);
}
/// Select a whitespace-delimited token without semantic bracket matching.
pub fn select_word(term: &mut Core, visible: (usize, usize)) {
    let mut point = selection_point(term, visible);
    let flags = term.grid()[point].flags;
    if flags.contains(Flags::WIDE_CHAR_SPACER) {
        point.column -= 1;
    } else if flags.contains(Flags::LEADING_WIDE_CHAR_SPACER) {
        point.line += 1;
        point.column = Column(0);
    }
    if term.grid()[point].c.is_whitespace() {
        begin_selection(term, visible);
        return;
    }
    let start = term.semantic_search_left(point);
    let end = term.semantic_search_right(point);
    let mut selection = Selection::new(SelectionType::Simple, start, Side::Left);
    selection.update(end, Side::Right);
    term.selection = Some(selection);
}
pub fn extend_selection(term: &mut Core, visible: (usize, usize)) {
    let point = selection_point(term, visible);
    if let Some(selection) = &mut term.selection {
        selection.update(point, Side::Left);
        selection.include_all();
    }
}
pub fn selected(term: &Core, start: (usize, usize), end: (usize, usize)) -> String {
    let offset = term.grid().display_offset() as i32;
    let (a, b) = if start <= end {
        (start, end)
    } else {
        (end, start)
    };
    term.bounds_to_string(
        Point::new(
            Line(a.0 as i32 - offset),
            Column(a.1.min(term.columns() - 1)),
        ),
        Point::new(
            Line(b.0 as i32 - offset),
            Column(b.1.min(term.columns() - 1)),
        ),
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn double_click_words_keep_punctuation_and_stop_at_unicode_whitespace() {
        for (text, word, cells) in [
            (
                "before  ./logs/build-error.txt:(retry)  after",
                "./logs/build-error.txt:(retry)",
                8..38,
            ),
            ("left\u{2003}café.txt\u{a0}right", "café.txt", 5..13),
            ("x 文件.txt z", "文件.txt", 2..10),
            ("x cafe\u{301}.txt z", "cafe\u{301}.txt", 2..10),
            ("left\tword-name\tright", "word-name", 8..17),
        ] {
            let (mut term, _) = create(4, 80);
            let mut parser: alacritty_terminal::vte::ansi::Processor =
                alacritty_terminal::vte::ansi::Processor::new();
            parser.advance(&mut term, text.as_bytes());
            // Include punctuation and both halves of wide characters.
            for col in cells {
                select_word(&mut term, (0, col));
                assert_eq!(
                    term.selection_to_string().as_deref(),
                    Some(word),
                    "{text:?} at {col}"
                );
            }
        }
        let (mut term, _) = create(2, 20);
        let mut parser: alacritty_terminal::vte::ansi::Processor =
            alacritty_terminal::vte::ansi::Processor::new();
        parser.advance(&mut term, b"left  right");
        select_word(&mut term, (0, 5));
        let range = term.selection.as_ref().unwrap().to_range(&term).unwrap();
        assert_eq!(range.start, range.end);
    }

    #[test]
    fn double_click_words_follow_wraps_and_scrolled_content_but_not_hard_newlines() {
        let (mut term, _) = create(4, 8);
        let mut parser: alacritty_terminal::vte::ansi::Processor =
            alacritty_terminal::vte::ansi::Processor::new();
        parser.advance(&mut term, b"abc/def-ghij ");
        select_word(&mut term, (1, 1));
        assert_eq!(term.selection_to_string().as_deref(), Some("abc/def-ghij"));
        let (mut term, _) = create(2, 12);
        let mut parser: alacritty_terminal::vte::ansi::Processor =
            alacritty_terminal::vte::ansi::Processor::new();
        parser.advance(&mut term, b"old/path\r\nnext\r\nlast");
        term.scroll_display(Scroll::Top);
        select_word(&mut term, (0, 4));
        assert_eq!(term.selection_to_string().as_deref(), Some("old/path"));
        select_word(&mut term, (1, 2));
        assert_eq!(term.selection_to_string().as_deref(), Some("next"));
    }
    #[test]
    fn themes_preserve_explicit_colors_and_resolve_inverse_defaults() {
        let (mut term, _) = create(4, 20);
        let mut parser: alacritty_terminal::vte::ansi::Processor =
            alacritty_terminal::vte::ansi::Processor::new();
        parser.advance(&mut term, b"A\x1b[38;2;213;220;229mB\x1b[0;7mC");
        let view = snapshot_with_colors(&term, [30, 38, 49], [246, 248, 250]);
        assert_eq!(view.cells[0].fg, [30, 38, 49]);
        assert_eq!(view.cells[1].fg, [213, 220, 229]);
        assert_eq!(view.cells[2].fg, [246, 248, 250]);
        assert_eq!(view.cells[2].bg, Some([30, 38, 49]));
    }
    #[test]
    fn configured_history_capacity_bounds_retained_output() {
        use alacritty_terminal::grid::Dimensions;
        let (mut term, _) = create_with_history(4, 20, 3);
        let mut parser: alacritty_terminal::vte::ansi::Processor =
            alacritty_terminal::vte::ansi::Processor::new();
        parser.advance(&mut term, b"1\r\n2\r\n3\r\n4\r\n5\r\n6\r\n7\r\n8\r\n");
        assert_eq!(term.grid().history_size(), 3);
    }
    #[test]
    fn vt_resize_alt_screen_and_wide_cells() {
        let (mut t, _) = create(5, 20);
        let mut p: alacritty_terminal::vte::ansi::Processor =
            alacritty_terminal::vte::ansi::Processor::new();
        p.advance(&mut t, "\x1b[31mred\x1b[0m 日本 e\u{301}".as_bytes());
        let v = snapshot(&t);
        assert_eq!(v.cells[0].fg, PALETTE[1]);
        assert!(v.cells.iter().any(|c| c.wide));
        assert!(v.cells.iter().any(|c| c.text == "e\u{301}"));
        p.advance(&mut t, b"\x1b[?1049heditor");
        assert!(t.mode().contains(TermMode::ALT_SCREEN));
        p.advance(&mut t, b"\x1b[?1049l");
        assert!(selected(&t, (0, 0), (0, 2)).contains("red"));
        t.resize(Size { rows: 8, cols: 40 });
        assert_eq!((t.screen_lines(), t.columns()), (8, 40));
    }
}
