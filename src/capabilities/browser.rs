//! Interactive, read-only browser. Navigating and searching are local.
//! Only an explicit refresh starts another batch of SDK probes.
use super::{deadline, display, exit_code, scan, Args, Requirements};
use crate::error::{Error, Result};
use crate::ui::{self, Key};
use serde_json::Value;
use std::time::Duration;

#[derive(Default)]
struct Browser {
    index: usize,
    detail: bool,
    scroll: usize,
    page: usize,
    query: String,
    typing: bool,
    notice: String,
}

#[derive(PartialEq, Debug)]
enum Action {
    Draw,
    Refresh,
    Quit,
}

impl Browser {
    fn key(&mut self, key: Key, count: usize) -> Action {
        if self.typing {
            match key {
                Key::Esc => {
                    self.query.clear();
                    self.typing = false;
                }
                Key::Enter => self.typing = false,
                Key::Char(c) if !c.is_control() && self.query.len() < 96 => self.query.push(c),
                Key::Space if self.query.len() < 96 => self.query.push(' '),
                Key::Back => {
                    self.query.pop();
                }
                Key::Clear => self.query.clear(),
                _ => return Action::Draw,
            }
            self.index = 0;
            return Action::Draw;
        }
        let last = count.saturating_sub(1);
        let step = self.page.max(1);
        match key {
            Key::Char('q') => return Action::Quit,
            Key::Esc if self.detail => self.detail = false,
            Key::Esc if !self.query.is_empty() => {
                self.query.clear();
                self.index = 0;
            }
            Key::Esc => return Action::Quit,
            Key::Char('r') => return Action::Refresh,
            Key::Char('/') => {
                self.detail = false;
                self.typing = true;
            }
            Key::Enter | Key::Tab if count > 0 => self.detail = !self.detail,
            Key::Right | Key::Char('l') => self.index = (self.index + 1).min(last),
            Key::Left | Key::Char('h') => self.index = self.index.saturating_sub(1),
            _ => {
                let (cursor, end) = if self.detail { (&mut self.scroll, usize::MAX) } else { (&mut self.index, last) };
                *cursor = match key {
                    Key::Up | Key::Char('k') => cursor.saturating_sub(1),
                    Key::Down | Key::Char('j') => cursor.saturating_add(1).min(end),
                    Key::PageUp => cursor.saturating_sub(step),
                    Key::PageDown => cursor.saturating_add(step).min(end),
                    Key::Home => 0,
                    Key::End => end,
                    _ => *cursor,
                };
                return Action::Draw;
            }
        }
        self.scroll = 0;
        Action::Draw
    }

    fn footer(&self, width: usize) -> String {
        let options = if self.typing {
            ["Enter apply   Esc clear", "Enter apply   Esc clear", "Esc clear"]
        } else if self.detail {
            [
                "Up/Down scroll   Left/Right computer   Esc back   r refresh   q quit",
                "Up/Down scroll   Esc back   q quit",
                "Esc back   q quit",
            ]
        } else {
            [
                "Up/Down select   Enter details   / find   r refresh   q quit",
                "Enter details   / find   r refresh   q quit",
                "Enter view  q quit",
            ]
        };
        ui::dim(options.iter().find(|s| s.len() <= width).copied().unwrap_or("q quit"))
    }

    fn frame(&mut self, list: &[display::Host<'_>], req: &Requirements, width: usize, height: usize) -> Vec<String> {
        if height < 5 || width < 20 {
            return vec![if width < 4 { String::new() } else { ui::fit("Resize or q to quit", width) }];
        }
        let cols = width - 2;
        let mut lines = vec![display::heading(list, cols)];
        if !self.notice.is_empty() {
            lines.push(ui::warn(&self.notice));
        } else if !req.is_empty() && height >= 9 {
            lines.push(display::requirements(req));
        }
        if self.typing || !self.query.is_empty() {
            lines.push(format!("{} {}{}", ui::accent("Find"), self.query, if self.typing { "_" } else { "" }));
        } else if height >= 16 {
            lines.push(String::new());
        }
        let available = height.saturating_sub(lines.len() + 1);
        self.index = self.index.min(list.len().saturating_sub(1));
        if list.is_empty() {
            self.detail = false;
            lines.push(ui::dim(if self.query.is_empty() {
                "No computers. Press r to retry."
            } else {
                "No matches. Esc clears the search."
            }));
        } else if self.detail {
            let view = list[self.index].detail(cols);
            self.page = available.max(1);
            self.scroll = self.scroll.min(view.len().saturating_sub(self.page));
            lines.extend(view.into_iter().skip(self.scroll).take(self.page));
        } else {
            let table = display::grid(list, cols, Some(self.index));
            let header = if available >= 5 { table.header } else { vec![] };
            let room = available.saturating_sub(header.len()).max(1);
            lines.extend(header.into_iter().map(|s| format!("  {s}")));
            let preview = room >= 10 && cols >= 44;
            let budget = if preview { (room / 2).max(4) } else { room };
            // Fill the viewport around the selected group, including its
            // continuation rows. A tall selection can always open in detail.
            let mut first = self.index;
            let mut last = self.index + 1;
            let mut used = table.groups[first].len();
            while first > 0 && used + table.groups[first - 1].len() <= budget && used <= budget / 2 {
                first -= 1;
                used += table.groups[first].len();
            }
            while last < table.groups.len() && used + table.groups[last].len() <= budget {
                used += table.groups[last].len();
                last += 1;
            }
            while first > 0 && used + table.groups[first - 1].len() <= budget {
                first -= 1;
                used += table.groups[first].len();
            }
            self.page = last - first;
            for (i, group) in table.groups.iter().enumerate().take(last).skip(first) {
                for (j, text) in group.iter().enumerate() {
                    let prefix = if i == self.index && j == 0 { ui::accent("> ") } else { "  ".into() };
                    lines.push(format!("{prefix}{text}"));
                }
            }
            if preview && used + 3 < room {
                lines.push(String::new());
                lines.push(format!("  {}", ui::rule(cols)));
                lines.extend(list[self.index].detail(cols).into_iter().map(|s| format!("  {s}")));
            }
        }
        lines.resize(height - 1, String::new());
        let keys = self.footer(width);
        let count = format!("{}/{}", if list.is_empty() { 0 } else { self.index + 1 }, list.len());
        lines.push(if ui::width(&keys) + count.len() + 2 <= width { ui::sides(&keys, &count, width) } else { keys });
        lines.into_iter().map(|s| ui::fit(&s, width)).collect()
    }
}

fn filtered<'a>(rows: &'a [Value], req: &Requirements, query: &str) -> Vec<display::Host<'a>> {
    let query = query.to_lowercase();
    display::hosts(rows, req).into_iter().filter(|h| h.contains(&query)).collect()
}

pub(super) fn run(args: &Args, req: &Requirements) -> Result<i32> {
    crate::signal::install();
    let mut terminal = ui::Terminal::enter()?;
    let mut view = Browser::default();
    let mut rows = vec![];
    std::thread::scope(|scope| {
        let start = || {
            let limit = deadline(None);
            let worker_limit = limit.clone();
            (limit, scope.spawn(move || scan(args, req, &worker_limit)))
        };
        let mut active = Some(start());
        let mut initial = true;
        let result = (|| loop {
            let list = filtered(&rows, req, &view.query);
            terminal.draw(|w, h| {
                if initial && w >= 20 && h >= 4 {
                    vec![
                        ui::bold("Capabilities"),
                        String::new(),
                        ui::fit("Checking computers and toolchains...", w),
                        ui::dim("q quit"),
                    ]
                } else {
                    view.frame(&list, req, w, h)
                }
            })?;
            loop {
                if crate::signal::stopped() {
                    return Ok(130);
                }
                if active.as_ref().is_some_and(|(_, job)| job.is_finished()) {
                    let (_, job) = active.take().expect("pending refresh");
                    match job.join().map_err(|_| Error::new("couldn't refresh capabilities"))? {
                        Ok(next) => {
                            let name = list.get(view.index).map(|h| &h.name);
                            let matches = filtered(&next, req, &view.query);
                            view.index = matches.iter().position(|h| Some(&h.name) == name).unwrap_or(0);
                            view.notice.clear();
                            initial = false;
                            rows = next;
                        }
                        Err(e) if initial => return Err(e),
                        Err(_) => view.notice = "Refresh failed. Showing previous results. Press r to retry.".into(),
                    }
                    break;
                }
                if !crossterm::event::poll(Duration::from_millis(80))? {
                    continue;
                }
                let key = ui::event_key(crossterm::event::read()?);
                if key == Key::Quit {
                    return Ok(130);
                }
                match view.key(key, list.len()) {
                    Action::Quit => return Ok(exit_code(&rows, req)),
                    Action::Refresh if active.is_none() => {
                        view.notice = "Refreshing computers and toolchains...".into();
                        active = Some(start());
                    }
                    _ => {}
                }
                break;
            }
        })();
        if let Some((limit, job)) = active {
            limit.cancel();
            let _ = job.join();
        }
        result
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn machines() -> Vec<Value> {
        (0..20)
            .map(|n| {
                json!({"name":format!("host-{n:02}"),"state":"connected","matches":true,"sharing":false,
          "features":{"os":["linux"], "tool":[if n==19 {"clang"} else {"git"}]},"resources":{"cores":n+2}})
            })
            .collect()
    }

    #[test]
    fn search_and_navigation_stay_local() {
        let mut b = Browser::default();
        let data = machines();
        let req = Requirements::default();
        for c in "/CLANG".chars() {
            assert_eq!(b.key(Key::Char(c), 20), Action::Draw);
        }
        let list = filtered(&data, &req, &b.query);
        assert_eq!(list.len(), 1);
        assert_eq!(list[0].name, "host-19");
        b.key(Key::Enter, 1);
        b.key(Key::Enter, 1);
        assert!(b.detail);
        b.key(Key::End, 1);
        let last = b.frame(&list, &req, 40, 6).join("\n");
        assert!(last.contains("clang"));
        b.key(Key::Esc, 1);
        assert!(!b.detail && !b.query.is_empty());
        b.key(Key::Esc, 1);
        assert!(b.query.is_empty());
        assert_eq!(b.key(Key::Char('r'), 20), Action::Refresh);
        assert_eq!(b.key(Key::Char('q'), 20), Action::Quit);
    }

    #[test]
    fn resize_keeps_selection_in_view_and_bounds_every_frame() {
        let mut b = Browser::default();
        let data = machines();
        let req = Requirements::default();
        let list = filtered(&data, &req, "");
        b.key(Key::End, list.len());
        for width in [1, 9, 20, 37, 44, 55, 80, 109, 139] {
            for height in [1, 4, 5, 8, 12, 24, 43] {
                let frame = b.frame(&list, &req, width, height);
                assert!(frame.len() <= height && frame.iter().all(|l| ui::width(l) <= width));
                if width >= 20 && height >= 5 {
                    assert!(ui::strip(&frame.join("\n")).contains("> host-19"), "{width}x{height}: {frame:?}");
                }
            }
        }
        assert!(b.frame(&[], &req, 50, 12).join("\n").contains("No computers"));
        b.query = "absent".into();
        assert!(b.frame(&[], &req, 50, 12).join("\n").contains("No matches"));
    }
}
