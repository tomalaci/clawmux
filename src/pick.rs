//! `clawmux pick`: choose a session with the arrow keys and attach to it.

use std::io::{IsTerminal, Read, Write, stdin, stdout};
use std::os::fd::AsRawFd;

use anyhow::{Result, bail};

use crate::config::{Config, NAME};
use crate::session;
use crate::tmux;

/// The terminal in raw mode on the alternate screen, put back on drop
/// (also when a panic unwinds).
struct Screen {
    saved: libc::termios,
}

impl Screen {
    fn enter() -> Result<Screen> {
        let fd = stdin().as_raw_fd();
        // SAFETY: termios is plain data; tcgetattr fills it for a terminal fd.
        let mut saved: libc::termios = unsafe { std::mem::zeroed() };
        if unsafe { libc::tcgetattr(fd, &mut saved) } != 0 {
            bail!("cannot read the terminal's settings");
        }
        let mut raw = saved;
        // SAFETY: cfmakeraw and tcsetattr only act on these values and fd.
        unsafe {
            libc::cfmakeraw(&mut raw);
            if libc::tcsetattr(fd, libc::TCSAFLUSH, &raw) != 0 {
                bail!("cannot put the terminal in raw mode");
            }
        }
        // Alternate screen, hidden cursor.
        print_now("\x1b[?1049h\x1b[?25l");
        Ok(Screen { saved })
    }
}

impl Drop for Screen {
    fn drop(&mut self) {
        print_now("\x1b[?25h\x1b[?1049l");
        // SAFETY: restores the settings read in `enter`.
        unsafe {
            libc::tcsetattr(stdin().as_raw_fd(), libc::TCSAFLUSH, &self.saved);
        }
    }
}

fn print_now(text: &str) {
    let mut out = stdout();
    let _ = out.write_all(text.as_bytes());
    let _ = out.flush();
}

/// Columns and rows of the terminal.
fn size() -> (usize, usize) {
    // SAFETY: winsize is plain data; TIOCGWINSZ fills it for a terminal fd.
    let mut ws: libc::winsize = unsafe { std::mem::zeroed() };
    let ok = unsafe { libc::ioctl(stdout().as_raw_fd(), libc::TIOCGWINSZ, &mut ws) } == 0;
    if ok && ws.ws_col > 0 && ws.ws_row > 0 {
        (ws.ws_col as usize, ws.ws_row as usize)
    } else {
        (80, 24)
    }
}

/// Whether input arrives within `ms` milliseconds.
fn ready(ms: i32) -> bool {
    let mut fd = libc::pollfd {
        fd: stdin().as_raw_fd(),
        events: libc::POLLIN,
        revents: 0,
    };
    // SAFETY: polls one descriptor that `fd` describes.
    unsafe { libc::poll(&mut fd, 1, ms) > 0 }
}

#[derive(Debug, PartialEq)]
enum Key {
    Up,
    Down,
    Enter,
    Quit,
    Other,
}

/// The keys in a chunk of terminal input: one read can hold several, as
/// when typing fast or pasting.
fn keys(mut input: &[u8]) -> Vec<Key> {
    let mut out = vec![];
    while !input.is_empty() {
        // An escape sequence: ESC [ or ESC O, then its final byte.
        let len = match input {
            [0x1b, b'[' | b'O', rest @ ..] => {
                2 + rest
                    .iter()
                    .position(|b| (0x40..=0x7e).contains(b))
                    .map_or(rest.len(), |i| i + 1)
            }
            _ => 1,
        };
        let (token, rest) = input.split_at(len);
        input = rest;
        out.push(match token {
            b"\x1b[A" | b"\x1bOA" | b"k" => Key::Up,
            b"\x1b[B" | b"\x1bOB" | b"j" => Key::Down,
            b"\r" | b"\n" => Key::Enter,
            // Esc, q, Ctrl-C, Ctrl-D.
            [0x1b] | b"q" | b"\x03" | b"\x04" => Key::Quit,
            _ => Key::Other,
        });
    }
    out
}

/// The keys typed next; none when nothing was typed for a while (to redraw
/// after a resize).
fn read_keys() -> Result<Vec<Key>> {
    if !ready(250) {
        return Ok(vec![]);
    }
    let mut buf = [0u8; 64];
    let mut n = stdin().read(&mut buf)?;
    if n == 0 {
        return Ok(vec![Key::Quit]);
    }
    // An escape sequence can arrive split; a lone Esc stays alone.
    while buf[n - 1] == 0x1b && n < buf.len() && ready(30) {
        n += stdin().read(&mut buf[n..])?;
    }
    Ok(keys(&buf[..n]))
}

fn draw(lines: &[String], index: usize) -> (usize, usize) {
    let (width, height) = size();
    let mut out = String::from("\x1b[2J\x1b[H\x1b[1m");
    let title = "sessions: arrows move, Enter attaches (resumes a stopped one), Esc quits";
    out.push_str(&truncate(title, width));
    out.push_str("\x1b[0m\x1b[3;1H");
    out.push_str(&truncate(&lines[0], width));
    for (i, line) in lines[1..].iter().enumerate().take(height.saturating_sub(4)) {
        out.push_str(&format!("\x1b[{};1H", i + 4));
        if i == index {
            out.push_str(&format!("\x1b[7m{}\x1b[0m", truncate(line, width)));
        } else {
            out.push_str(&truncate(line, width));
        }
    }
    print_now(&out);
    (width, height)
}

fn choose(lines: &[String]) -> Result<Option<usize>> {
    let _screen = Screen::enter()?;
    let mut index = 0usize;
    let count = lines.len() - 1; // the first line is the header
    let mut drawn = draw(lines, index);
    loop {
        let keys = read_keys()?;
        for key in &keys {
            match key {
                Key::Up => index = (index + count - 1) % count,
                Key::Down => index = (index + 1) % count,
                Key::Enter => return Ok(Some(index)),
                Key::Quit => return Ok(None),
                Key::Other => {}
            }
        }
        if !keys.is_empty() || size() != drawn {
            drawn = draw(lines, index);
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
    if !stdin().is_terminal() || !stdout().is_terminal() {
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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn splits_input_into_keys() {
        assert_eq!(keys(b"\x1b[A"), [Key::Up]);
        assert_eq!(keys(b"\x1bOB"), [Key::Down]);
        assert_eq!(keys(b"k"), [Key::Up]);
        assert_eq!(keys(b"\r"), [Key::Enter]);
        assert_eq!(keys(b"\x1b"), [Key::Quit]);
        assert_eq!(keys(b"\x03"), [Key::Quit]);
        assert_eq!(keys(b"x"), [Key::Other]);
        // Several keys in one read.
        assert_eq!(keys(b"\x1b[B\r"), [Key::Down, Key::Enter]);
        assert_eq!(keys(b"jjk"), [Key::Down, Key::Down, Key::Up]);
        // Unknown sequences (right arrow, F5) are skipped whole.
        assert_eq!(
            keys(b"\x1b[C\x1b[15~j"),
            [Key::Other, Key::Other, Key::Down]
        );
    }
}
