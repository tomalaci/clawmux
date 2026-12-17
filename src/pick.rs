//! `clawmux pick`: choose a session with the arrow keys and attach to it.

use std::io::{IsTerminal, Write, stdout};

use anyhow::{Result, bail};
use crossterm::cursor::{Hide, MoveTo, Show};
use crossterm::event::{Event, KeyCode, KeyEventKind, KeyModifiers, read};
use crossterm::style::{Attribute, Print, SetAttribute};
use crossterm::terminal::{self, Clear, ClearType, EnterAlternateScreen, LeaveAlternateScreen};
use crossterm::{execute, queue};

use crate::config::{Config, NAME};
use crate::session;
use crate::tmux;

struct Screen;

impl Screen {
    fn enter() -> Result<Screen> {
        terminal::enable_raw_mode()?;
        execute!(stdout(), EnterAlternateScreen, Hide)?;
        Ok(Screen)
    }
}

impl Drop for Screen {
    fn drop(&mut self) {
        let _ = execute!(stdout(), Show, LeaveAlternateScreen);
        let _ = terminal::disable_raw_mode();
    }
}

fn choose(lines: &[String]) -> Result<Option<usize>> {
    let _screen = Screen::enter()?;
    let mut index = 0usize;
    let count = lines.len() - 1; // the first line is the header
    loop {
        let (width, height) = terminal::size()?;
        let width = width as usize;
        let mut out = stdout();
        queue!(
            out,
            Clear(ClearType::All),
            MoveTo(0, 0),
            SetAttribute(Attribute::Bold)
        )?;
        let title = "sessions: arrows move, Enter attaches (resumes a stopped one), Esc quits";
        queue!(
            out,
            Print(&title[..title.len().min(width)]),
            SetAttribute(Attribute::Reset)
        )?;
        queue!(out, MoveTo(0, 2), Print(truncate(&lines[0], width)))?;
        for (i, line) in lines[1..]
            .iter()
            .enumerate()
            .take((height as usize).saturating_sub(4))
        {
            queue!(out, MoveTo(0, i as u16 + 3))?;
            if i == index {
                queue!(
                    out,
                    SetAttribute(Attribute::Reverse),
                    Print(truncate(line, width)),
                    SetAttribute(Attribute::Reset)
                )?;
            } else {
                queue!(out, Print(truncate(line, width)))?;
            }
        }
        out.flush()?;
        if let Event::Key(key) = read()? {
            if key.kind != KeyEventKind::Press {
                continue;
            }
            let ctrl = key.modifiers.contains(KeyModifiers::CONTROL);
            match key.code {
                KeyCode::Up | KeyCode::Char('k') => index = (index + count - 1) % count,
                KeyCode::Down | KeyCode::Char('j') => index = (index + 1) % count,
                KeyCode::Enter => return Ok(Some(index)),
                KeyCode::Esc | KeyCode::Char('q') => return Ok(None),
                KeyCode::Char('c') | KeyCode::Char('d') if ctrl => return Ok(None),
                _ => {}
            }
        }
    }
}

fn truncate(line: &str, width: usize) -> String {
    line.chars().take(width.saturating_sub(1)).collect()
}

pub fn cmd_pick(config: &Config, group: Option<&str>) -> Result<()> {
    let rows = session::rows(false, group)?;
    if rows.is_empty() {
        println!("no sessions (create one with `{NAME} create <name> --group <group>`)");
        return Ok(());
    }
    if !std::io::stdin().is_terminal() {
        bail!("pick needs an interactive terminal");
    }
    let lines = session::format_rows(&rows);
    let Some(chosen) = choose(&lines)? else {
        return Ok(());
    };
    let name = &rows[chosen].name;
    if !tmux::has(name) {
        session::cmd_resume(config, Some(name), None)?;
    }
    session::cmd_attach(name)
}
