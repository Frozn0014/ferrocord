//! The installer's plugin list: tick boxes under category headings, narrowed
//! by typing. `inquire`'s own multi-select can't show headings, and its
//! "check all" unticks whatever the search has hidden.

use std::io::{Write, stdout};

use anyhow::Result;
use crossterm::event::{self, Event, KeyCode, KeyEvent, KeyEventKind, KeyModifiers};
use crossterm::style::{Color, Stylize};
use crossterm::terminal::{self, Clear, ClearType};
use crossterm::{cursor, execute, queue};
use ferrocord_core::Category;

// Both help lines fit a terminal 80 wide.
const HELP: &str = "Type to search  Space: check  →: check all  ←: uncheck all  Enter: confirm";
/// Help while a search hides some plugins, which → and ← then leave alone.
const HELP_SEARCH: &str =
    "Esc: clear search  Space: check  →/←: check/uncheck shown  Enter: confirm";

/// Shown on the search line until something is typed.
const SEARCH_HINT: &str = " (start typing to filter the list)";

/// A line of the list.
#[derive(Debug, PartialEq)]
enum Row {
    Heading(&'static str),
    /// A plugin, by its place in [`Picker::plugins`].
    Plugin(usize),
}

/// What a key press leads to.
#[derive(Debug, PartialEq)]
enum Step {
    Stay,
    Confirm,
    Cancel,
}

struct Picker {
    categories: &'static [Category],
    /// Every plugin with whether it's ticked, in menu order.
    plugins: Vec<(&'static str, bool)>,
    search: String,
    /// The highlighted plugin, counting only those shown.
    cursor: usize,
}

impl Picker {
    fn new(categories: &'static [Category], ticked: impl Fn(&str) -> bool) -> Self {
        Picker {
            categories,
            plugins: categories
                .iter()
                .flat_map(|c| c.plugins)
                .map(|&(name, _)| (name, ticked(name)))
                .collect(),
            search: String::new(),
            cursor: 0,
        }
    }

    /// The list as the search leaves it; categories with no match are left
    /// out.
    fn rows(&self) -> Vec<Row> {
        let mut rows = Vec::new();
        for category in self.categories {
            let mut heading = Some(Row::Heading(category.name));
            for (name, _) in category.search(&self.search) {
                if let Some(i) = self.plugins.iter().position(|p| p.0 == name) {
                    rows.extend(heading.take());
                    rows.push(Row::Plugin(i));
                }
            }
        }
        rows
    }

    /// The plugins shown.
    fn shown(&self) -> Vec<usize> {
        self.rows()
            .into_iter()
            .filter_map(|row| match row {
                Row::Plugin(i) => Some(i),
                Row::Heading(_) => None,
            })
            .collect()
    }

    fn tick_shown(&mut self, on: bool) {
        for i in self.shown() {
            self.plugins[i].1 = on;
        }
    }

    fn press(&mut self, key: KeyEvent) -> Step {
        let shown = self.shown();
        let last = shown.len().saturating_sub(1);
        let ctrl = key.modifiers.contains(KeyModifiers::CONTROL);
        // AltGr, which types characters on many layouts, reads as Ctrl+Alt.
        let typed = !ctrl || key.modifiers.contains(KeyModifiers::ALT);
        match key.code {
            KeyCode::Char('c') if ctrl => return Step::Cancel,
            KeyCode::Enter => return Step::Confirm,
            KeyCode::Esc if self.search.is_empty() => return Step::Cancel,
            KeyCode::Esc => self.set_search(String::new()),
            KeyCode::Up => self.cursor = self.cursor.checked_sub(1).unwrap_or(last),
            KeyCode::Down if self.cursor >= last => self.cursor = 0,
            KeyCode::Down => self.cursor += 1,
            KeyCode::Home | KeyCode::PageUp => self.cursor = 0,
            KeyCode::End | KeyCode::PageDown => self.cursor = last,
            KeyCode::Right => self.tick_shown(true),
            KeyCode::Left => self.tick_shown(false),
            KeyCode::Char(' ') => {
                if let Some(&i) = shown.get(self.cursor) {
                    self.plugins[i].1 = !self.plugins[i].1;
                }
            }
            KeyCode::Backspace => {
                let mut search = self.search.clone();
                search.pop();
                self.set_search(search);
            }
            KeyCode::Char(c) if typed => self.set_search(format!("{}{c}", self.search)),
            _ => {}
        }
        Step::Stay
    }

    fn set_search(&mut self, search: String) {
        if search != self.search {
            self.search = search;
            self.cursor = 0;
        }
    }

    fn description(&self, name: &str) -> &'static str {
        self.categories
            .iter()
            .flat_map(|c| c.plugins)
            .find(|p| p.0 == name)
            .map_or("", |p| p.1)
    }

    /// The prompt as lines that fit a terminal of `width` by `height`, so
    /// that none wraps and [`draw`] knows how many there are. A list too long
    /// to fit scrolls to keep the highlighted plugin in view.
    fn lines(&self, message: &str, width: usize, height: usize) -> Vec<(String, Look)> {
        let rows = self.rows();
        let selected = self.shown().get(self.cursor).copied();
        let mut list: Vec<(String, Look)> = Vec::new();
        let mut at = 0;
        for row in &rows {
            match *row {
                Row::Heading(name) => list.push((format!("  {name}"), Look::Heading)),
                Row::Plugin(i) => {
                    let (name, on) = self.plugins[i];
                    let here = selected == Some(i);
                    if here {
                        at = list.len();
                    }
                    list.push((
                        format!(
                            "{} [{}] {name}: {}",
                            if here { '>' } else { ' ' },
                            if on { 'x' } else { ' ' },
                            self.description(name)
                        ),
                        if here { Look::Selected } else { Look::Plain },
                    ));
                }
            }
        }
        if list.is_empty() {
            list.push((
                "  No plugin matches. Esc clears the search.".into(),
                Look::Dim,
            ));
        }
        // Less the prompt, the search, the help, and the line the cursor
        // rests on.
        let room = height.saturating_sub(4).max(1);
        let first = at
            .saturating_sub(room / 2)
            .min(list.len().saturating_sub(room));

        let on = self.plugins.iter().filter(|p| p.1).count();
        let hint = if self.search.is_empty() {
            SEARCH_HINT
        } else {
            ""
        };
        let mut lines = vec![
            (
                format!("? {message} ({on} of {} on)", self.plugins.len()),
                Look::Prompt,
            ),
            (format!("  Search: {}_{hint}", self.search), Look::Plain),
        ];
        lines.extend(list.into_iter().skip(first).take(room));
        let help = if self.search.is_empty() {
            HELP
        } else {
            HELP_SEARCH
        };
        lines.push((format!("[{help}]"), Look::Dim));
        // The last column stays empty: some terminals wrap on filling it.
        for (text, _) in &mut lines {
            *text = text.chars().take(width.saturating_sub(1)).collect();
        }
        lines
    }
}

#[derive(Clone, Copy, Debug, PartialEq)]
enum Look {
    Prompt,
    Heading,
    Selected,
    Plain,
    Dim,
}

/// Turns raw mode off and the cursor back on, however the prompt ends.
struct RawMode;

impl RawMode {
    fn enter() -> Result<Self> {
        terminal::enable_raw_mode()?;
        let raw = RawMode;
        execute!(stdout(), cursor::Hide)?;
        Ok(raw)
    }
}

impl Drop for RawMode {
    fn drop(&mut self) {
        let _ = execute!(stdout(), cursor::Show);
        let _ = terminal::disable_raw_mode();
    }
}

/// Replaces the `before` lines drawn last time with `lines`.
fn draw(before: usize, lines: &[(String, Look)]) -> Result<()> {
    let mut out = stdout().lock();
    erase(&mut out, before)?;
    for (text, look) in lines {
        let text = text.as_str();
        let styled = match look {
            Look::Prompt => text.with(Color::Green),
            Look::Heading => text.with(Color::Yellow).bold(),
            Look::Selected => text.with(Color::Cyan),
            Look::Plain => text.stylize(),
            Look::Dim => text.with(Color::DarkGrey),
        };
        write!(out, "{styled}\r\n")?;
    }
    out.flush()?;
    Ok(())
}

fn erase(out: &mut impl Write, lines: usize) -> Result<()> {
    if lines > 0 {
        // Moving up 0 lines would still move up 1.
        queue!(out, cursor::MoveUp(lines.min(u16::MAX as usize) as u16))?;
    }
    queue!(
        out,
        cursor::MoveToColumn(0),
        Clear(ClearType::FromCursorDown)
    )?;
    Ok(())
}

/// Asks which plugins to turn on, starting with those `ticked`. Returns every
/// plugin with its answer, or `None` if the user cancelled.
pub fn pick(
    message: &str,
    categories: &'static [Category],
    ticked: impl Fn(&str) -> bool,
) -> Result<Option<Vec<(&'static str, bool)>>> {
    let mut picker = Picker::new(categories, ticked);
    let raw = RawMode::enter()?;
    let mut drawn = 0;
    let step = loop {
        let (width, height) = terminal::size()?;
        let lines = picker.lines(message, width.into(), height.into());
        draw(drawn, &lines)?;
        drawn = lines.len();
        // Windows also reports key releases.
        if let Event::Key(key) = event::read()?
            && key.kind != KeyEventKind::Release
        {
            match picker.press(key) {
                Step::Stay => {}
                step => break step,
            }
        }
    };
    erase(&mut stdout(), drawn)?;
    drop(raw);
    if step == Step::Cancel {
        println!("> {message} <canceled>");
        return Ok(None);
    }
    let on = picker.plugins.iter().filter(|p| p.1).count();
    println!("> {message} {on} of {}", picker.plugins.len());
    Ok(Some(picker.plugins))
}

#[cfg(test)]
mod tests {
    use super::*;

    const CATEGORIES: &[Category] = &[
        Category {
            name: "Fruit",
            plugins: &[("Apple", "red"), ("Banana", "yellow")],
        },
        Category {
            name: "Tools",
            plugins: &[("Hammer", "hits red nails")],
        },
    ];

    fn picker() -> Picker {
        Picker::new(CATEGORIES, |name| name == "Banana")
    }

    fn press(picker: &mut Picker, code: KeyCode) -> Step {
        picker.press(KeyEvent::new(code, KeyModifiers::NONE))
    }

    fn search(picker: &mut Picker, text: &str) {
        for c in text.chars() {
            press(picker, KeyCode::Char(c));
        }
    }

    fn ticked(picker: &Picker) -> Vec<&str> {
        let on = picker.plugins.iter().filter(|p| p.1);
        on.map(|p| p.0).collect()
    }

    #[test]
    fn plugins_are_listed_under_their_category() {
        use Row::{Heading, Plugin};
        let mut p = picker();
        assert_eq!(
            p.rows(),
            [
                Heading("Fruit"),
                Plugin(0),
                Plugin(1),
                Heading("Tools"),
                Plugin(2)
            ]
        );
        search(&mut p, "hammer");
        assert_eq!(p.rows(), [Heading("Tools"), Plugin(2)]);
    }

    #[test]
    fn check_all_only_touches_what_the_search_shows() {
        let mut p = picker();
        search(&mut p, "red");
        press(&mut p, KeyCode::Right);
        assert_eq!(ticked(&p), ["Apple", "Banana", "Hammer"]);
        press(&mut p, KeyCode::Left);
        assert_eq!(ticked(&p), ["Banana"]);
    }

    #[test]
    fn space_ticks_the_highlighted_match() {
        let mut p = picker();
        search(&mut p, "red");
        press(&mut p, KeyCode::Down);
        press(&mut p, KeyCode::Char(' '));
        assert_eq!(ticked(&p), ["Banana", "Hammer"]);
        // The highlight wraps around.
        press(&mut p, KeyCode::Down);
        assert_eq!(p.cursor, 0);
        press(&mut p, KeyCode::Up);
        assert_eq!(p.cursor, 1);
    }

    #[test]
    fn a_search_without_matches_does_nothing() {
        let mut p = picker();
        search(&mut p, "zzz");
        for key in [
            KeyCode::Up,
            KeyCode::Down,
            KeyCode::End,
            KeyCode::Char(' '),
            KeyCode::Right,
        ] {
            assert_eq!(press(&mut p, key), Step::Stay);
        }
        assert_eq!(ticked(&p), ["Banana"]);
        assert!(p.lines("?", 80, 30)[2].0.contains("No plugin matches"));
    }

    #[test]
    fn escape_clears_the_search_before_it_cancels() {
        let mut p = picker();
        search(&mut p, "red");
        assert_eq!(press(&mut p, KeyCode::Esc), Step::Stay);
        assert!(p.search.is_empty());
        assert_eq!(press(&mut p, KeyCode::Esc), Step::Cancel);
        let ctrl_c = KeyEvent::new(KeyCode::Char('c'), KeyModifiers::CONTROL);
        assert_eq!(p.press(ctrl_c), Step::Cancel);
    }

    #[test]
    fn the_search_line_hints_at_typing_until_something_is_typed() {
        let mut p = picker();
        assert!(p.lines("?", 80, 30)[1].0.ends_with(SEARCH_HINT));
        search(&mut p, "red");
        assert_eq!(p.lines("?", 80, 30)[1].0, "  Search: red_");
    }

    #[test]
    fn the_help_fits_80_columns() {
        for help in [HELP, HELP_SEARCH] {
            assert!(help.chars().count() + 2 < 80);
        }
    }

    #[test]
    fn lines_fit_the_terminal_with_the_highlight_in_view() {
        let mut p = picker();
        for _ in 0..3 {
            let lines = p.lines("Which?", 20, 6);
            assert!(lines.len() < 6);
            assert!(lines.iter().all(|(text, _)| text.chars().count() < 20));
            assert!(lines.iter().any(|(_, look)| *look == Look::Selected));
            press(&mut p, KeyCode::Down);
        }
    }
}
