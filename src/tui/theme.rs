//! The `new` theme (`.prd/32-tui-themes.md`): the dashboard in dark violet.
//!
//! The drawing code knows one palette, the terminal's named colours in
//! `ui.rs`'s `mod palette`, and that is the `classic` theme. For `new`,
//! [`paint`] rewrites the finished frame: every named colour becomes a
//! [`Token`], the default background becomes the surface the cell lies on,
//! DIM text becomes the muted token and reverse video the selection. A cell
//! that already names an RGB colour (the model-name gradients, the
//! endpoint-origin rows) keeps it.
//!
//! One thing cannot be read off the finished frame: on the cursor row a
//! gauge's reversed fill and a reversed word are the same cell. So the
//! accounts table draws its gauges through [`solid_fill`] under `new`, and
//! every reversed cell [`paint`] meets is a selection or a caret.

use std::collections::HashMap;

use ratatui::buffer::Buffer;
use ratatui::layout::{Position, Rect};
use ratatui::style::{Color, Modifier};
use ratatui::text::Line;
use twolab_tui::color::{best_color, ColorLevel, Rgb};

use super::ui::{ClickTarget, MainChrome, Surface};

/// One colour of the theme: its RGB value, and the xterm palette index drawn
/// on a terminal without true colour. The indices are picked by hand: the
/// nearest match puts the selection on the same grey as an OpenAI row,
/// `magenta` and `error` on one pink, and `border` under 3:1.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) struct Token {
    rgb: Rgb,
    indexed: u8,
}

impl Token {
    const fn new(rgb: Rgb, indexed: u8) -> Token {
        Token { rgb, indexed }
    }

    pub(super) const fn color(self, level: ColorLevel) -> Color {
        match level {
            ColorLevel::TrueColor => Color::Rgb(self.rgb.0, self.rgb.1, self.rgb.2),
            ColorLevel::Ansi256 | ColorLevel::Ansi16 => Color::Indexed(self.indexed),
        }
    }
}

/// The frame under everything.
pub(super) const BG: Token = Token::new((0x0d, 0x08, 0x1a), 232);
/// The body of a tab drawn over MAIN.
pub(super) const PANEL: Token = Token::new((0x14, 0x0d, 0x25), 233);
/// The body of a modal, a card, a menu or a toast.
pub(super) const RAISED: Token = Token::new((0x21, 0x14, 0x31), 234);
/// A selected row or item.
pub(super) const SELECTION: Token = Token::new((0x30, 0x20, 0x3f), 236);
/// Rules, frames and dividers.
pub(super) const BORDER: Token = Token::new((0x8c, 0x6d, 0xa6), 103);
/// Text and values.
pub(super) const TEXT: Token = Token::new((0xe8, 0xde, 0xf5), 189);
/// Labels, hints, everything the terminal palette draws grey or DIM.
pub(super) const MUTED: Token = Token::new((0xaa, 0x9c, 0xbd), 146);
/// Focus and actions; the codex group.
pub(super) const CYAN: Token = Token::new((0x20, 0xc9, 0xcf), 44);
/// The open tab; the claude group.
pub(super) const MAGENTA: Token = Token::new((0xff, 0x51, 0x88), 204);
/// Healthy, and a gauge with room.
pub(super) const SUCCESS: Token = Token::new((0xbd, 0xd8, 0x5b), 149);
/// Warnings, a gauge filling up; the grok group.
pub(super) const WARNING: Token = Token::new((0xef, 0xad, 0x67), 215);
/// Failures, a gauge past its limit.
pub(super) const ERROR: Token = Token::new((0xff, 0x6b, 0x8e), 210);
/// Running; the gemini group.
pub(super) const BLUE: Token = Token::new((0x7e, 0x9c, 0xfa), 111);

/// The xterm index of the Google endpoint's slate tint. Its nearest match is
/// the grey of an OpenAI row, and the two origins must stay apart.
const GOOGLE_INDEXED: Color = Color::Indexed(17);

/// A gauge's line with its reverse-video fill as a background instead: the
/// level's colour behind the frame's own dark. The fill then says of itself
/// what it is, also on a reversed row, where the row's reverse would hide it.
pub(super) fn solid_fill(mut line: Line<'static>) -> Line<'static> {
    for span in &mut line.spans {
        if let (true, Some(level)) = (
            span.style.add_modifier.contains(Modifier::REVERSED),
            span.style.fg,
        ) {
            span.style = span
                .style
                .bg(level)
                .fg(Color::Black)
                .remove_modifier(Modifier::REVERSED);
        }
    }
    line
}

/// The token a terminal-palette colour stands for; `None` for a colour that
/// is already fixed. Every named colour has its arm, so a hue added to the
/// palette is given a token here.
fn token(color: Color) -> Option<Token> {
    Some(match color {
        Color::Reset | Color::White => TEXT,
        Color::Black => BG,
        Color::Gray | Color::DarkGray => MUTED,
        Color::Cyan | Color::LightCyan => CYAN,
        Color::Magenta | Color::LightMagenta => MAGENTA,
        Color::Green | Color::LightGreen => SUCCESS,
        Color::Yellow | Color::LightYellow => WARNING,
        Color::Red | Color::LightRed => ERROR,
        Color::Blue | Color::LightBlue => BLUE,
        Color::Rgb(..) | Color::Indexed(_) => return None,
    })
}

/// What the frame recorded about itself that a cell cannot say: the surfaces
/// drawn over MAIN with their ground, bottom first, and the tab strips'
/// labels.
fn surfaces(main: &MainChrome) -> (Vec<(Rect, Token)>, Vec<Rect>) {
    let (mut grounds, mut tabs) = (Vec::new(), Vec::new());
    for (rect, target) in main.hits.iter() {
        match target {
            ClickTarget::Surface(Surface::Overlay) => grounds.push((rect, PANEL)),
            ClickTarget::Surface(Surface::Menu | Surface::Card) | ClickTarget::Toast(_) => {
                grounds.push((rect, RAISED));
            }
            ClickTarget::Tab(_) | ClickTarget::RawTab(_) => tabs.push(rect),
            // `Surface::Modal` is the whole screen a modal holds; its popup
            // is in the modal's own layout.
            _ => {}
        }
    }
    let text_modals = [&main.input_modal, &main.account_modal];
    let popups = text_modals.into_iter().flatten().map(|m| m.outer);
    let viewer = main.raw_modal.iter().map(|m| m.area);
    grounds.extend(popups.chain(viewer).map(|rect| (rect, RAISED)));
    (grounds, tabs)
}

/// How many cells a cell's glyph covers, itself included: 1 or 2.
fn glyph_cells(symbol: &str) -> usize {
    twolab_tui::text::width(symbol).clamp(1, 2)
}

/// Repaint a finished frame in the theme's tokens. Pure: the frame, what it
/// recorded while it was drawn (`None` for the connecting screen, which has
/// no surfaces) and the terminal's colour depth go in, colours and modifiers
/// change, text never does.
pub(super) fn paint(buf: &mut Buffer, main: Option<&MainChrome>, level: ColorLevel) {
    let (grounds, tabs) = main.map(surfaces).unwrap_or_default();
    // A cell's own RGB: kept in true colour, else the nearest index. A
    // gradient is a few dozen colours over a few hundred cells.
    let mut nearest: HashMap<Rgb, Color> = HashMap::new();
    let mut fixed = |color: Color| match color {
        Color::Rgb(r, g, b) if level != ColorLevel::TrueColor => {
            if color == super::ui::GOOGLE_ACTIVITY_BG {
                return GOOGLE_INDEXED;
            }
            *nearest
                .entry((r, g, b))
                .or_insert_with(|| best_color((r, g, b), ColorLevel::Ansi256))
        }
        other => other,
    };
    let area = buf.area;
    for y in area.top()..area.bottom() {
        // Which cells are reversed: a wide glyph's second cell, which ratatui
        // leaves blank and plain, with its first. Two spare cells at the end.
        let mut reversed = vec![false; usize::from(area.width) + 2];
        for (i, x) in (area.left()..area.right()).enumerate() {
            let cell = &buf[(x, y)];
            if cell.modifier.contains(Modifier::REVERSED) {
                reversed[i..i + glyph_cells(cell.symbol())].fill(true);
            }
        }
        for (i, x) in (area.left()..area.right()).enumerate() {
            let at = Position::new(x, y);
            let cell = &mut buf[(x, y)];
            // DIM is quiet text, and everything behind a modal.
            let quiet = cell.modifier.contains(Modifier::DIM);
            let plain = cell.bg == Color::Reset;
            // A solid block: a caret, which is one reversed glyph on its own,
            // or the open tab.
            let block = reversed[i] && plain && !quiet;
            let alone = (i == 0 || !reversed[i - 1]) && !reversed[i + glyph_cells(cell.symbol())];
            let caret = block && alone;
            let open_tab = block && tabs.iter().any(|tab| tab.contains(at));
            let bg = if caret {
                Some(TEXT)
            } else if open_tab {
                Some(MAGENTA)
            } else if plain && reversed[i] {
                Some(SELECTION)
            } else if plain {
                let ground = grounds.iter().rev().find(|(rect, _)| rect.contains(at));
                Some(ground.map_or(BG, |(_, token)| *token))
            } else {
                // A gauge's fill, or an endpoint tint.
                token(cell.bg).map(|fill| if quiet { SELECTION } else { fill })
            };
            let fg = if caret || open_tab {
                Some(BG)
            } else if quiet {
                Some(MUTED)
            } else {
                token(cell.fg)
            };
            let line = cell
                .symbol()
                .starts_with(|c| matches!(c, '\u{2500}'..='\u{257f}'));
            // A rule or a frame without a hue of its own.
            let fg = match fg {
                Some(TEXT | MUTED) if line => Some(BORDER),
                other => other,
            };
            cell.bg = bg.map_or_else(|| fixed(cell.bg), |token| token.color(level));
            cell.fg = fg.map_or_else(|| fixed(cell.fg), |token| token.color(level));
            cell.modifier.remove(Modifier::DIM | Modifier::REVERSED);
            if reversed[i] {
                cell.modifier.insert(Modifier::BOLD);
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use ratatui::style::Style;
    use twolab_tui::color::{contrast_ratio, xterm_rgb, MIN_TEXT_CONTRAST};

    /// WCAG's minimum for a line that separates or frames something.
    const MIN_EDGE_CONTRAST: f64 = 3.0;

    /// The endpoint tint of an OpenAI row (`ui.rs`'s palette).
    const OPENAI_ROW: Color = Color::Rgb(40, 40, 40);

    const LEVELS: [ColorLevel; 2] = [ColorLevel::TrueColor, ColorLevel::Ansi256];

    fn rgb(color: Color) -> Rgb {
        match color {
            Color::Rgb(r, g, b) => (r, g, b),
            Color::Indexed(i) => xterm_rgb(i),
            other => panic!("not a fixed colour: {other:?}"),
        }
    }

    /// Every pair a frame can draw, in true colour and in the 256-colour
    /// table: text at least 4.5:1 and a border at least 3:1 on each surface,
    /// on the selection and on both endpoint tints; and the frame's own
    /// colour at least 4.5:1 as text on each solid block (a gauge's fill,
    /// the open tab, a caret).
    #[test]
    fn tui_theme_tokens_meet_their_contrast_on_every_background() {
        for level in LEVELS {
            let grounds = [
                ("bg", BG.color(level)),
                ("panel", PANEL.color(level)),
                ("raised", RAISED.color(level)),
                ("selection", SELECTION.color(level)),
                ("openai row", fixed(OPENAI_ROW, level)),
                (
                    "google row",
                    fixed(crate::tui::ui::GOOGLE_ACTIVITY_BG, level),
                ),
            ];
            let inks = [
                ("text", TEXT, MIN_TEXT_CONTRAST),
                ("muted", MUTED, MIN_TEXT_CONTRAST),
                ("cyan", CYAN, MIN_TEXT_CONTRAST),
                ("magenta", MAGENTA, MIN_TEXT_CONTRAST),
                ("success", SUCCESS, MIN_TEXT_CONTRAST),
                ("warning", WARNING, MIN_TEXT_CONTRAST),
                ("error", ERROR, MIN_TEXT_CONTRAST),
                ("blue", BLUE, MIN_TEXT_CONTRAST),
                ("border", BORDER, MIN_EDGE_CONTRAST),
            ];
            for (on, ground) in grounds {
                for (name, ink, least) in inks {
                    let ratio = contrast_ratio(rgb(ink.color(level)), rgb(ground));
                    assert!(ratio >= least, "{level:?}: {name} on {on} is {ratio:.2}:1");
                }
            }
            for (name, block) in [
                ("a green fill", SUCCESS),
                ("a yellow fill", WARNING),
                ("a red fill", ERROR),
                ("the open tab", MAGENTA),
                ("the caret", TEXT),
            ] {
                let ratio = contrast_ratio(rgb(BG.color(level)), rgb(block.color(level)));
                assert!(
                    ratio >= MIN_TEXT_CONTRAST,
                    "{level:?}: text on {name} is {ratio:.2}:1"
                );
            }
        }
    }

    /// Two things that must read apart never share a palette index: the
    /// surfaces, the selection and both endpoint tints; and the inks.
    #[test]
    fn tui_theme_colours_stay_apart_in_256_colours() {
        let level = ColorLevel::Ansi256;
        let apart = |colors: &[Color]| {
            for (i, a) in colors.iter().enumerate() {
                assert!(!colors[i + 1..].contains(a), "{a:?} twice in {colors:?}");
            }
        };
        apart(&[
            BG.color(level),
            PANEL.color(level),
            RAISED.color(level),
            SELECTION.color(level),
            fixed(OPENAI_ROW, level),
            fixed(crate::tui::ui::GOOGLE_ACTIVITY_BG, level),
        ]);
        apart(
            &[
                TEXT, MUTED, CYAN, MAGENTA, SUCCESS, WARNING, ERROR, BLUE, BORDER,
            ]
            .map(|t| t.color(level)),
        );
    }

    /// `color` as [`paint`] leaves a cell's own RGB at `level`.
    fn fixed(color: Color, level: ColorLevel) -> Color {
        let mut buf = Buffer::empty(Rect::new(0, 0, 1, 1));
        buf[(0, 0)].set_bg(color);
        paint(&mut buf, None, level);
        buf[(0, 0)].bg
    }

    /// One row of `cells` (symbol, style), painted in true colour.
    fn painted(cells: &[(&str, Style)]) -> Buffer {
        let width = u16::try_from(cells.len()).expect("a short row");
        let mut buf = Buffer::empty(Rect::new(0, 0, width, 1));
        for (x, (symbol, style)) in (0u16..).zip(cells) {
            buf[(x, 0)].set_symbol(symbol).set_style(*style);
        }
        paint(&mut buf, None, ColorLevel::TrueColor);
        buf
    }

    fn colors(buf: &Buffer, x: u16) -> (Color, Color) {
        (buf[(x, 0)].fg, buf[(x, 0)].bg)
    }

    fn pair(fg: Token, bg: Token) -> (Color, Color) {
        (
            fg.color(ColorLevel::TrueColor),
            bg.color(ColorLevel::TrueColor),
        )
    }

    /// Grey and DIM text is muted, a line glyph without a hue is a border
    /// (the section rules are drawn in the default foreground), and none
    /// keeps DIM; a hue keeps its weight, also on a line glyph.
    #[test]
    fn tui_theme_quiet_text_is_muted_and_lines_are_borders() {
        let grey = Style::new().fg(Color::DarkGray);
        let dim = Style::new().add_modifier(Modifier::DIM);
        let buf = painted(&[
            ("a", grey),
            ("─", grey),
            ("b", dim),
            ("│", dim),
            ("c", dim.fg(Color::Cyan)),
            (
                "d",
                Style::new().fg(Color::Red).add_modifier(Modifier::BOLD),
            ),
            ("─", Style::new()),
            ("┌", Style::new().fg(Color::Cyan)),
        ]);
        assert_eq!(colors(&buf, 0), pair(MUTED, BG));
        assert_eq!(colors(&buf, 1), pair(BORDER, BG));
        assert_eq!(colors(&buf, 2), pair(MUTED, BG));
        assert_eq!(colors(&buf, 3), pair(BORDER, BG));
        assert_eq!(colors(&buf, 4), pair(MUTED, BG));
        assert_eq!(colors(&buf, 5), pair(ERROR, BG));
        assert_eq!(buf[(5, 0)].modifier, Modifier::BOLD);
        assert_eq!(colors(&buf, 6), pair(BORDER, BG));
        assert_eq!(colors(&buf, 7), pair(CYAN, BG));
        assert!((0..5).all(|x| buf[(x, 0)].modifier.is_empty()), "{buf:?}");
    }

    /// A reversed stretch is a selection: its background, each word's own
    /// colour, bold. One reversed cell on its own is a caret, a solid block
    /// (the selection colour would hide it), and a wide glyph is one cell.
    #[test]
    fn tui_theme_reverse_video_is_a_selection_or_a_caret() {
        let on = Style::new().add_modifier(Modifier::REVERSED);
        let off = Style::new();
        let buf = painted(&[
            (">", on),
            ("m", on.fg(Color::Magenta)),
            ("g", on.fg(Color::DarkGray)),
            (" ", off),
            ("한", on),
            // What ratatui leaves behind a wide glyph.
            (" ", off),
            ("글", on),
            (" ", off),
            (" ", off),
            ("|", on),
            (" ", off),
            ("한", on),
            (" ", off),
            (" ", off),
        ]);
        assert_eq!(colors(&buf, 0), pair(TEXT, SELECTION));
        assert_eq!(colors(&buf, 1), pair(MAGENTA, SELECTION));
        assert_eq!(colors(&buf, 2), pair(MUTED, SELECTION));
        assert_eq!(colors(&buf, 3), pair(TEXT, BG));
        assert_eq!(colors(&buf, 4), pair(TEXT, SELECTION), "wide text");
        assert_eq!(colors(&buf, 6), pair(TEXT, SELECTION), "wide text");
        assert_eq!(colors(&buf, 9), pair(BG, TEXT), "a caret");
        assert_eq!(colors(&buf, 11), pair(BG, TEXT), "a caret on a wide glyph");
        assert!(buf[(0, 0)].modifier.contains(Modifier::BOLD));
        assert!(buf
            .content()
            .iter()
            .all(|c| !c.modifier.contains(Modifier::REVERSED)));
    }

    /// An endpoint tint is the row's origin and wins over the selection: a
    /// selected OpenAI cell keeps `#282828` and reads as selected by weight.
    /// A gradient keeps its colour, except behind a modal (DIM).
    #[test]
    fn tui_theme_keeps_rgb_cells_also_when_selected() {
        let tint = OPENAI_ROW;
        let pink = Color::Rgb(255, 121, 198);
        let row = Style::new().bg(tint).fg(Color::White);
        let on = Modifier::REVERSED;
        let buf = painted(&[
            ("a", row),
            ("b", row.add_modifier(on)),
            ("c", row.add_modifier(on)),
            ("d", Style::new().fg(pink)),
            ("e", Style::new().fg(pink).add_modifier(Modifier::DIM)),
        ]);
        let text = TEXT.color(ColorLevel::TrueColor);
        assert_eq!(colors(&buf, 0), (text, tint));
        for x in [1, 2] {
            assert_eq!(colors(&buf, x), (text, tint));
            assert_eq!(buf[(x, 0)].modifier, Modifier::BOLD);
        }
        assert_eq!(buf[(3, 0)].fg, pink);
        assert_eq!(buf[(4, 0)].fg, MUTED.color(ColorLevel::TrueColor));
    }

    /// A gauge's fill reaches the frame as a background: in the level's
    /// colour with dark text on it, and faint behind a modal.
    #[test]
    fn tui_theme_gauge_fills_are_blocks_of_their_level() {
        let fill = Style::new()
            .fg(Color::Green)
            .add_modifier(Modifier::REVERSED | Modifier::BOLD);
        let rest = Style::new().fg(Color::Green);
        let line = solid_fill(Line::from(vec![
            ratatui::text::Span::styled("2d", fill),
            ratatui::text::Span::styled(" 3h", rest),
        ]));
        assert_eq!(line.spans[1].style, rest, "the empty part is as it was");
        let style = line.spans[0].style;
        assert_eq!(
            (style.fg, style.bg),
            (Some(Color::Black), Some(Color::Green))
        );
        assert!(style.sub_modifier.contains(Modifier::REVERSED));
        assert!(style.add_modifier.contains(Modifier::BOLD));
        // On the cursor row the row's own reverse is under it.
        let row = Style::new().add_modifier(Modifier::REVERSED);
        let mut buf = Buffer::empty(Rect::new(0, 0, 5, 1));
        buf.set_style(buf.area, row);
        buf.set_line(0, 0, &line, 5);
        paint(&mut buf, None, ColorLevel::TrueColor);
        assert_eq!(colors(&buf, 0), pair(BG, SUCCESS));
        assert_eq!(colors(&buf, 1), pair(BG, SUCCESS));
        let behind = painted(&[("2", style.add_modifier(Modifier::DIM))]);
        assert_eq!(colors(&behind, 0), pair(MUTED, SELECTION));
    }
}
