//! Render only the public inventory. The private probe also contains paths
//! and device identifiers, neither of which should reach a terminal.
use super::Requirements;
use crate::ui::{self, Tone};
use serde_json::Value;

pub(super) struct Host<'a> {
    row: &'a Value,
    pub name: String,
    state: &'static str,
    tone: Tone,
    note: String,
    full_scan: bool,
}

fn status(row: &Value, req: &Requirements) -> (&'static str, Tone, String) {
    use Tone::*;
    let reason = row["reason"].as_str().unwrap_or_default();
    match row["state"].as_str() {
        Some("connected") => {}
        Some("needs_login") => return ("Sign in", Warn, format!("hc machine login {}", name(row))),
        Some("connecting") => return ("Connecting", Warn, "Waiting for hc".into()),
        _ => return ("Offline", Bad, "Check the connection with hc machine ls".into()),
    }
    if row["matches"] != true {
        return match row["assessment"].as_str() {
            Some("missing" | "insufficient") => ("No match", Dim, reason.replace("missing capability ", "Missing ")),
            _ if reason == "host readiness unavailable" => {
                ("Unknown", Warn, "No host report. Try herdr-pool doctor".into())
            }
            _ => ("Unknown", Warn, reason.into()),
        };
    }
    if row["assessment"] == "reserved" {
        return ("Reserved", Warn, "All matching devices are reserved".into());
    }
    if let Some(reason) = row["compute"]["reason"].as_str() {
        return match reason {
            "paused" => ("Paused", Warn, "New jobs paused".into()),
            "disabled for automatic placement" => ("Manual", Dim, "Select explicitly with --on".into()),
            "job limit reached" | "low free memory" | "high CPU load" => ("Busy", Warn, reason.into()),
            _ => ("Blocked", Warn, reason.into()),
        };
    }
    if req.device() && row["sharing"] != true {
        return ("Blocked", Warn, "Device jobs need sharing enabled".into());
    }
    if row["disabled"] == true {
        return ("Manual", Dim, "Select explicitly with --on".into());
    }
    if row["sharing"].is_null() {
        return ("Unknown", Warn, "Could not check sharing".into());
    }
    ("Ready", Good, String::new())
}

fn name(row: &Value) -> String {
    row["name"].as_str().unwrap_or("?").replace(char::is_control, "?")
}

pub(super) fn hosts<'a>(rows: &'a [Value], req: &Requirements) -> Vec<Host<'a>> {
    let mut list: Vec<_> = rows
        .iter()
        .map(|row| {
            let (state, tone, note) = status(row, req);
            Host { row, name: name(row), state, tone, note, full_scan: req.is_empty() }
        })
        .collect();
    list.sort_by_key(|h| (h.tone != Tone::Good, h.row["features"].is_null(), h.tone == Tone::Bad));
    list
}

fn gib(mib: u64) -> String {
    if (1..52).contains(&mib) {
        return "<0.1".into();
    }
    format!("{:.1}", mib as f64 / 1024.0)
}

impl Host<'_> {
    pub fn contains(&self, query: &str) -> bool {
        query.is_empty()
            || self.name.to_lowercase().contains(query)
            || self.state.to_lowercase().contains(query)
            || self.row["features"].to_string().to_lowercase().contains(query)
    }

    fn status(&self) -> String {
        let mark = if self.tone == Tone::Good { ui::g().dot } else { ui::g().ring };
        ui::paint(self.tone, format!("{mark} {}", self.state))
    }

    fn values(&self, key: &str) -> Vec<&str> {
        let mut values: Vec<_> =
            self.row["features"][key].as_array().into_iter().flatten().filter_map(Value::as_str).collect();
        // The wire format uses string sets, so e.g. 9 comes after 17.
        if super::VERSION.contains(&key) || key == "android-emulator" {
            values.sort_by_cached_key(|v| {
                v.split('.').map(|s| s.parse::<u128>().unwrap_or_default()).collect::<Vec<_>>()
            });
        }
        values
    }

    fn metric(&self, key: &str) -> Option<u64> {
        self.row["resources"][key].as_u64()
    }

    fn platform(&self) -> String {
        let os = match self.values("os").first().copied() {
            Some("macos") => "macOS",
            Some("linux") => "Linux",
            Some("windows") => "Windows",
            Some("wsl") => "WSL",
            _ => "",
        };
        format!("{os} {}", self.values("arch").join(" ")).trim().to_owned()
    }

    fn memory(&self, meter: Option<usize>) -> String {
        let total = self.metric("ram-gib");
        let Some(free) = self.metric("free-ram-mib") else {
            return total.map(|t| format!("? / {t} GiB")).unwrap_or_default();
        };
        let Some(total) = total.filter(|&n| n > 0) else {
            return format!("{} GiB", gib(free));
        };
        let bar = if meter.is_some() {
            let ratio = free as f64 / 1024.0 / total as f64;
            format!("{}  ", ui::meter(ratio, 6, if ratio < 0.1 { Tone::Warn } else { Tone::Accent }))
        } else {
            String::new()
        };
        let value = format!("{} / {total} GiB", gib(free));
        format!("{bar}{}", ui::pad_left(&value, meter.unwrap_or_default()))
    }

    fn mobile(&self, kind: &str, sdk: &str) -> String {
        if let Some(version) = self.values(kind).last() {
            let label = if kind == "ios-simulator" { "Sim" } else { "AVD" };
            return format!("{label} {version}");
        }
        self.values(sdk).last().map(|v| format!("SDK {v}")).unwrap_or_default()
    }

    fn android(&self) -> String {
        let phone = self.values("android-device").last().map(|v| format!("Phone {v}"));
        let rest = self.mobile("android-emulator", "android-sdk");
        phone.into_iter().chain((!rest.is_empty()).then_some(rest)).collect::<Vec<_>>().join(", ")
    }

    fn gpu(&self) -> String {
        let mut parts = vec![];
        if !self.values("gpu").is_empty() {
            parts.push("NVIDIA".into());
        }
        if !self.values("cuda").is_empty() {
            parts.push("CUDA".into());
        }
        if let Some(v) = self.metric("vram-mib") {
            parts.push(format!("{} GiB", gib(v)));
        }
        parts.join(" ")
    }

    fn devices(&self, kind: &str) -> String {
        let Some(idle) = self.row["available_devices"][kind].as_u64() else {
            let sdk = if kind == "ios-simulator" { "ios-sdk" } else { "android-sdk" };
            let unknown = self.row["unknown"].as_array().is_some_and(|fields| fields.iter().any(|k| k == kind));
            if kind != "android-device" && self.full_scan && !unknown && !self.values(sdk).is_empty() {
                return "None idle".into();
            }
            return String::new();
        };
        let mut count = format!("{idle} idle");
        if let Some(n) = self.row["unreserved_devices"][kind].as_u64() {
            count += &format!(", {n} unreserved");
        }
        format!("{} ({count})", self.values(kind).join(", "))
    }

    fn sharing(&self) -> String {
        match self.row["sharing"].as_bool() {
            Some(true) => format!(
                "On   Jobs {}   Agents {}",
                self.row["compute"]["jobs"].as_u64().unwrap_or(0),
                self.row["compute"]["agents"].as_u64().unwrap_or(0)
            ),
            Some(false) => "Off".into(),
            None => "Unknown".into(),
        }
    }

    pub fn detail(&self, width: usize) -> Vec<String> {
        let mut lines = vec![];
        ui::wrap_into(&mut lines, &format!("{}   {}", ui::bold(&self.name), self.status()), width, 0);
        if !self.note.is_empty() {
            ui::wrap_into(&mut lines, &self.note, width, 2);
        }
        if self.row["features"].is_null() {
            return lines;
        }
        let mut field = |key: &str, text: String| {
            if text.is_empty() {
                return;
            }
            let indent = if width >= 46 { 16 } else { 4 };
            let first = lines.len();
            ui::wrap_into(&mut lines, &text, width, indent);
            if indent == 16 {
                lines[first].replace_range(..indent, &format!("  {}", ui::dim(ui::pad(key, 14))));
            } else {
                lines.insert(first, format!("  {}", ui::dim(key)));
            }
        };
        let mut system = vec![self.platform()];
        if let Some(cpu) = self.metric("cores") {
            system.push(format!("{cpu} cores"));
        }
        field("System", system.join("   "));
        field("RAM free", self.memory((width >= 58).then_some(0)));
        if let Some(n) = self.metric("disk-gib") {
            field("Disk free", format!("{n} GiB"));
        }
        field("Sharing", self.sharing());
        field("GPU / free", self.gpu());
        for (key, label) in [
            ("xcode", "Xcode"),
            ("ios-sdk", "iOS SDK"),
            ("ios-runtime", "iOS runtime"),
            ("ios-simulator", "Simulators"),
            ("android-sdk", "Android SDK"),
            ("android-image", "Images"),
            ("android-accel", "Acceleration"),
            ("android-emulator", "Android AVDs"),
            ("android-device", "Phones"),
            ("jdk", "JDK"),
            ("tool", "Tools"),
        ] {
            let text = if super::DEVICE.contains(&key) { self.devices(key) } else { self.values(key).join(", ") };
            field(label, text);
        }
        field(
            "Unverified",
            self.row["unknown"]
                .as_array()
                .into_iter()
                .flatten()
                .filter_map(Value::as_str)
                .collect::<Vec<_>>()
                .join(", "),
        );
        lines
    }
}

pub(super) fn heading(list: &[Host<'_>], width: usize) -> String {
    let ready = list.iter().filter(|h| h.tone == Tone::Good).count();
    let count = format!("{ready} of {} ready", list.len());
    let left =
        format!("{}   {}", ui::bold("Capabilities"), if ready > 0 { ui::good(&count) } else { ui::warn(&count) });
    if ui::width(&left) > width {
        return ui::fit(&count, width);
    }
    let right =
        ["Manual", "Reserved", "Busy", "Blocked", "Paused", "Unknown", "Offline", "Sign in", "Connecting", "No match"]
            .into_iter()
            .filter_map(|state| {
                let count = list.iter().filter(|h| h.state == state).count();
                (count > 0).then(|| format!("{count} {}", state.to_lowercase()))
            })
            .collect::<Vec<_>>()
            .join("   ");
    if right.is_empty() || ui::width(&left) + right.len() + 4 > width {
        left
    } else {
        ui::sides(&left, &ui::dim(right), width)
    }
}

pub(super) fn requirements(req: &Requirements) -> String {
    if req.is_empty() {
        return String::new();
    }
    format!("Requires  {}", req.0.iter().cloned().collect::<Vec<_>>().join(", "))
}

const HEADINGS: [&str; 11] = [
    "Machine",
    "Status",
    "Platform",
    "Cores",
    "RAM free",
    "Disk free",
    "Sharing",
    "iOS",
    "Android",
    "GPU / free",
    "JDK",
];

type Cells = [String; HEADINGS.len()];

fn cells(host: &Host<'_>, selected: bool) -> Cells {
    [
        if selected { ui::accent(ui::bold(&host.name)) } else { ui::bold(&host.name) },
        host.status(),
        host.platform(),
        host.metric("cores").map(|v| v.to_string()).unwrap_or_default(),
        host.memory(None),
        host.metric("disk-gib")
            .map(|v| if v >= 1024 { format!("{:.1} TiB", v as f64 / 1024.0) } else { format!("{v} GiB") })
            .unwrap_or_default(),
        match host.row["sharing"].as_bool() {
            Some(true) => ui::good("On"),
            Some(false) => ui::dim("Off"),
            None if host.row["features"].is_object() => ui::warn("?"),
            None => String::new(),
        },
        host.mobile("ios-simulator", "ios-sdk"),
        host.android(),
        host.gpu(),
        host.values("jdk").join(", "),
    ]
}

/// Each group is one machine. Keeping its continuation lines together
/// lets the interactive view scroll by computer, even in a narrow pane.
pub(super) struct Grid {
    pub header: Vec<String>,
    pub groups: Vec<Vec<String>>,
}

pub(super) fn grid(list: &[Host<'_>], width: usize, selected: Option<usize>) -> Grid {
    let mut data: Vec<_> = list.iter().enumerate().map(|(i, h)| cells(h, selected == Some(i))).collect();
    let mut sizes: [usize; HEADINGS.len()] = std::array::from_fn(|c| {
        let size = data.iter().map(|r| ui::width(&r[c])).max().unwrap_or(0);
        if size == 0 {
            0
        } else {
            size.max(HEADINGS[c].len())
        }
    });
    let total = |n: usize| sizes[..n].iter().filter(|&&w| w != 0).map(|w| w + 2).sum::<usize>().saturating_sub(2);
    // Keep platform columns together. Version lists can always be opened
    // in the inventory when they would crowd out other computers.
    let cols = [HEADINGS.len(), 10, 7, 6].into_iter().find(|&n| total(n) <= width).unwrap_or(0);
    if cols > 0 && sizes[4] > 0 && total(cols) + 8 <= width {
        for (row, host) in data.iter_mut().zip(list) {
            row[4] = host.memory(Some(sizes[4]));
        }
        sizes[4] += 8;
    }
    let table_row = |row: &Cells, header: bool| {
        let mut line = String::new();
        for c in 0..cols {
            if sizes[c] == 0 {
                continue;
            }
            if !line.is_empty() {
                line.push_str("  ");
            }
            let cell = if header {
                ui::dim(HEADINGS[c])
            } else if row[c].is_empty() {
                ui::dim("-")
            } else {
                row[c].clone()
            };
            line += &if (3..=5).contains(&c) { ui::pad_left(&cell, sizes[c]) } else { ui::pad(&cell, sizes[c]) };
        }
        line.trim_end().to_owned()
    };
    let mut header = vec![];
    if let Some(first) = data.first().filter(|_| cols > 0) {
        let text = table_row(first, true);
        header.push(text);
        header.push(ui::rule(width));
    }
    let mut groups = Vec::new();
    for (row, h) in data.iter().zip(list) {
        let mut lines = vec![];
        if cols == 0 {
            let first = format!("{}   {}", row[0], row[1]);
            if ui::width(&first) <= width {
                lines.push(ui::sides(&row[0], &row[1], width));
            } else {
                ui::wrap_into(&mut lines, &row[0], width, 0);
                ui::wrap_into(&mut lines, &row[1], width, 2);
            }
            if h.row["features"].is_object() {
                let mut parts = vec![];
                if !row[2].is_empty() {
                    parts.push(row[2].clone())
                }
                if !row[3].is_empty() {
                    parts.push(format!("{} cores", row[3]))
                }
                if !row[4].is_empty() {
                    parts.push(format!("{} RAM free", row[4]))
                }
                if !row[5].is_empty() {
                    parts.push(format!("{} disk free", row[5]))
                }
                flow(&mut lines, parts, width);
            }
        } else if h.row["features"].is_null() {
            let start = format!("{}  {}", ui::pad(&row[0], sizes[0]), ui::pad(&row[1], sizes[1]));
            if ui::width(&start) + 2 + ui::width(&h.note) <= width {
                lines.push(format!("{start}  {}", ui::dim(&h.note)));
                groups.push(lines);
                continue;
            }
            lines.push(start.trim_end().to_owned());
        } else {
            lines.push(table_row(row, false));
        }
        if !h.note.is_empty() {
            ui::wrap_into(&mut lines, &ui::paint(h.tone, &h.note), width, 2);
        }
        if cols < 10 {
            let mut parts = vec![];
            for c in cols.max(6)..10 {
                if !row[c].is_empty() {
                    parts.push(if c == 9 { format!("{} free", row[c]) } else { format!("{} {}", HEADINGS[c], row[c]) });
                }
            }
            flow(&mut lines, parts, width);
        }
        groups.push(lines);
    }
    Grid { header, groups }
}

// Wrap whole facts first. A number should stay next to its unit.
fn flow(lines: &mut Vec<String>, parts: Vec<String>, width: usize) {
    let mut line = String::new();
    for part in parts {
        if !line.is_empty() && ui::width(&line) + ui::width(&part) + 5 > width {
            ui::wrap_into(lines, &line, width, 2);
            line.clear();
        }
        if !line.is_empty() {
            line.push_str("   ");
        }
        line += &part;
    }
    if !line.is_empty() {
        ui::wrap_into(lines, &line, width, 2);
    }
}

pub(super) fn snapshot(rows: &[Value], req: &Requirements, width: usize, details: bool) -> String {
    let inset = if width >= 42 { 2 } else { 0 };
    let width = width.saturating_sub(inset).clamp(16, 160);
    let list = hosts(rows, req);
    let mut lines = vec![heading(&list, width)];
    if !req.is_empty() {
        ui::wrap_into(&mut lines, &requirements(req), width, 0);
    }
    if list.is_empty() {
        ui::wrap_into(&mut lines, "No computers found. Check hc machine ls.", width, 0);
    } else if details {
        for host in &list {
            lines.push(String::new());
            lines.extend(host.detail(width));
        }
    } else {
        lines.push(String::new());
        let Grid { header, groups } = grid(&list, width, None);
        let cards = header.is_empty();
        lines.extend(header);
        for (index, group) in groups.into_iter().enumerate() {
            if cards && index > 0 {
                lines.push(String::new());
            }
            lines.extend(group);
        }
        lines.push(String::new());
        let hint = if width >= 68 {
            "Browse   herdr-pool capabilities --tui     All versions   --details"
        } else {
            "--tui  Browse    --details  All versions"
        };
        ui::wrap_into(&mut lines, &ui::dim(hint), width, 0);
    }
    lines
        .into_iter()
        .map(|line| if line.is_empty() { line } else { format!("{:inset$}{line}", "") })
        .collect::<Vec<_>>()
        .join("\n")
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::capabilities::{exit_code, plain};
    use serde_json::json;

    fn machines() -> Vec<Value> {
        vec![
            json!({"name":"local","state":"connected","matches":true,"sharing":false,
                "features":{"android-sdk":["35","37.2","37.10","9"],"android-image":["35"],"arch":["arm64"],"os":["macos"],
                    "jdk":["17","26","9"],"ios-simulator":["27.3"],"tool":["cargo","git","python3","swift"]},
                "available_devices":{"ios-simulator":12},"unreserved_devices":null,
                "resources":{"cores":12,"ram-gib":32,"free-ram-mib":19333,"disk-gib":44}}),
            json!({"name":"old-host","state":"unreachable","reason":"host readiness unavailable","matches":false}),
            json!({"name":"desktop-windows","state":"connected","matches":true,"sharing":true,
                "features":{"arch":["x86_64"],"os":["windows"],"gpu":["nvidia"],"tool":["dotnet"]},
                "resources":{"vram-mib":13629,"cores":32,"disk-gib":139,"ram-gib":31,"free-ram-mib":22229},
                "compute":{"jobs":2,"agents":0,"ready":true}}),
        ]
    }

    #[test]
    fn compares_computers_and_explains_failures() {
        let rows = machines();
        let text = ui::strip(&snapshot(&rows, &Requirements::default(), 139, false));
        assert!(text.contains("2 of 3 ready") && text.contains("hc machine ls"));
        assert!(text.find("old-host") > text.find("desktop-windows"));
        let mac = text.lines().find(|line| line.contains("local")).unwrap();
        for field in ["macOS arm64", "18.9 / 32 GiB", "Sim 27.3", "SDK 37.10", "44 GiB"] {
            assert!(mac.contains(field), "{mac:?}");
        }
        assert!(text.contains("NVIDIA 13.3 GiB"));
        assert!(text.contains("Sharing") && mac.contains("Off") && mac.contains("9, 17, 26"));
        assert!(text.lines().any(|l| l.contains("desktop-windows") && l.contains("On")));
        let narrow = ui::strip(&snapshot(&rows, &Requirements::default(), 39, false));
        assert!(narrow.contains("Sharing On") && narrow.contains("Sharing Off"));
        assert!(!text.contains("tool=") && !text.contains("python3"));
        let details = ui::strip(&snapshot(&rows, &Requirements::default(), 79, true));
        for expected in ["12 idle", "9, 17, 26", "35, 37.2, 37.10", "python3", "Jobs 2"] {
            assert!(details.contains(expected), "{details}");
        }
        assert!(!details.contains("unreserved"));
        assert!(details.contains("None idle"));
    }

    #[test]
    fn fits_small_panes_and_unbroken_names_without_leaking_controls() {
        let mut rows = machines();
        rows[0]["name"] = json!("long-host-name-with-a-very-long-tail-01234567ボード\n\u{001b}[2J");
        rows[0]["features"]["tool"] = json!(["tool_with_a_long_name_that_reaches_the_last_cell"]);
        for width in 19..=153 {
            for details in [true, false] {
                let report = snapshot(&rows, &Requirements::default(), width, details);
                for line in report.lines() {
                    assert!(ui::width(line) <= width, "{width}: {line}");
                }
                let text = ui::strip(&report);
                assert!(text.contains("Offline") && text.contains("Ready"), "{text}");
                assert!(!report.contains("\x1b[2J"));
            }
        }
        assert!(snapshot(&[], &Requirements::default(), 40, false).contains("No computers"));
    }

    #[test]
    fn inventory_matches_are_distinct_from_compute_admission() {
        let mut rows = machines();
        let req = Requirements::parse(["ios-simulator=27.3"].into_iter()).unwrap();
        rows.truncate(1);
        assert!(snapshot(&rows, &req, 79, false).contains("Device jobs need sharing"));
        assert_eq!(exit_code(&rows, &req), 0);
        rows[0]["assessment"] = json!("reserved");
        rows[0]["sharing"] = json!(true);
        rows[0]["unreserved_devices"] = json!({"ios-simulator":0});
        let text = snapshot(&rows, &req, 79, true);
        assert!(text.contains("Reserved") && text.contains("0 unreserved"));
        rows[0]["assessment"] = json!("missing");
        rows[0]["matches"] = json!(false);
        rows[0]["reason"] = json!("missing capability ios-simulator=27.3");
        assert_eq!(exit_code(&rows, &req), 1);
        assert!(snapshot(&rows, &req, 79, false).contains("Missing ios-simulator=27.3"));
    }

    #[test]
    fn plain_lines_stay_script_compatible() {
        let row = json!({"name":"host","features":{"os":["linux"],"tool":["cargo","git"]},"resources":{"cores":1},"compute":{"reason":"paused"}});
        assert_eq!(plain(&row, &Requirements::default()), "host  paused  os=linux tool=cargo,git cores=1");
        assert_eq!(plain(&machines()[1], &Requirements::default()), "old-host  host readiness unavailable  ");
    }
}
