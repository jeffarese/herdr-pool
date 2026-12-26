use super::{render, Panel};
use crate::error::Result;
use crate::ui;
use crossterm::cursor::{Hide, MoveTo};
use crossterm::style::Print;
use crossterm::terminal::{self, Clear, ClearType, EnterAlternateScreen, LeaveAlternateScreen};
use crossterm::{execute, queue};
use std::io::{self, Write};

/// The raw-mode guard owns cursor visibility and the original termios.
/// Leave the alternate screen first, even if a draw or key read fails.
pub(super) struct Terminal {
    _raw: ui::Raw,
    size: (u16, u16),
    lines: Vec<String>,
}

impl Terminal {
    pub fn enter() -> Result<Self> {
        let guard = Self { _raw: ui::Raw::on()?, size: (0, 0), lines: Vec::new() };
        execute!(io::stdout(), EnterAlternateScreen, Hide)?;
        Ok(guard)
    }

    pub fn draw(&mut self, panel: &mut Panel) -> Result<()> {
        let size = terminal::size()?;
        let width = usize::from(size.0).clamp(1, 500);
        let height = usize::from(size.1).clamp(1, 300);
        let lines = render::frame(panel, width.saturating_sub(1), height);
        let mut bytes = Vec::new();
        if self.size != size {
            queue!(bytes, Clear(ClearType::All))?;
            self.lines.clear();
        }
        // Never paint through the bottom-right corner. Update changed
        // lines only, in one write, so stable machines don't flicker.
        for i in 0..lines.len().max(self.lines.len()) {
            if self.lines.get(i) != lines.get(i) {
                queue!(bytes, MoveTo(0, i as u16), Clear(ClearType::CurrentLine))?;
                if let Some(line) = lines.get(i) {
                    queue!(bytes, Print(line))?;
                }
            }
        }
        if !bytes.is_empty() {
            let mut out = io::stdout().lock();
            out.write_all(&bytes)?;
            out.flush()?;
        }
        self.size = size;
        self.lines = lines;
        Ok(())
    }
}

impl Drop for Terminal {
    fn drop(&mut self) {
        let _ = execute!(io::stdout(), LeaveAlternateScreen);
    }
}
