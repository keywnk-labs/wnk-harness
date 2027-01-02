//! Local CLI accounting. Keep the price that applied to each call so changes
//! to models.toml cannot reprice earlier conversations.

use std::collections::BTreeMap;
use std::fs::{self, File};
use std::io::{self, BufRead, BufReader, Write};
use std::path::{Path, PathBuf};
use std::time::Instant;

use anyhow::{Context, bail};
use chrono::{DateTime, Datelike, Days, FixedOffset, Local, NaiveDate};
use serde::{Deserialize, Serialize};

use crate::UsageKind;
use crate::usage::Usage;

#[derive(Serialize, Deserialize)]
struct Record {
    /// When it ended, with the offset of local time then: its calendar day does not move with the time zone.
    at: DateTime<FixedOffset>,
    session: String,
    elapsed_ms: u64,
    tools: u64,
    requests: Vec<Usage>,
}

impl Record {
    fn append(&self, home: &Path) -> io::Result<()> {
        let dir = home.join("usage");
        fs::create_dir_all(&dir)?;
        let path = dir.join(self.at.format("%Y-%m.jsonl").to_string());
        let mut line = serde_json::to_vec(self)?;
        line.push(b'\n');
        // Other CLI processes write to the same monthly file. A line goes in one write to its end.
        File::options().append(true).create(true).open(path)?.write_all(&line)
    }
}

/// What one turn or local command used, from its [`Event::Usage`](crate::Event::Usage) reports.
pub(super) struct Meter {
    start: Instant,
    pub requests: Vec<Usage>,
    pub tools: u64,
}

impl Meter {
    pub fn begin() -> Self {
        Self { start: Instant::now(), requests: Vec::new(), tools: 0 }
    }

    pub fn finish(self, session: &str, home: &Path, notes: &mut dyn Write) -> io::Result<()> {
        let Self { start, requests, tools } = self;
        let Some(first) = requests.first() else { return Ok(()) };
        let mut totals = Totals::default();
        for request in &requests {
            totals.add(request);
        }
        let stats = totals.summary();
        let model = &first.model;
        let context = context(&requests).map(|s| format!(" · {s}")).unwrap_or_default();
        let line =
            trf!("[{model} · {stats} · tools {tools}{context}]", "[{model} · {stats} · {tools} 次工具呼叫{context}]");
        let record = Record {
            at: Local::now().fixed_offset(),
            session: session.to_owned(),
            elapsed_ms: start.elapsed().as_millis() as u64,
            tools,
            requests,
        };
        if let Err(error) = record.append(home) {
            writeln!(notes, "{}", trf!("Could not save usage: {error}", "無法儲存用量：{error}"))?;
        }
        writeln!(notes, "{line}")
    }
}

fn context(requests: &[Usage]) -> Option<String> {
    let last = requests.iter().rev().find(|r| r.kind == UsageKind::Conversation)?;
    let tokens = last.tokens.total?;
    let window = last.window;
    let percent = 100.0 * tokens as f64 / window as f64;
    Some(trf!("context {tokens}/{window} ({percent:.1}%)", "上下文 {tokens}/{window} ({percent:.1}%)"))
}

#[derive(Default)]
struct Totals {
    calls: usize,
    total: Option<u64>,
    input: Option<u64>,
    cached: Option<u64>,
    output: Option<u64>,
    cost: Option<u128>,
    unpriced: usize,
    missing: usize,
}

impl Totals {
    fn add(&mut self, used: &Usage) {
        let t = used.tokens;
        let count = |sum: &mut Option<u64>, n: Option<u64>| {
            if let Some(n) = n {
                *sum.get_or_insert(0) += n;
            }
        };
        self.calls += 1;
        count(&mut self.total, t.total);
        count(&mut self.input, t.input);
        count(&mut self.cached, t.cached);
        count(&mut self.output, t.output);
        if t.total.is_none() || t.input.is_none() || t.output.is_none() {
            self.missing += 1;
        }
        match used.price.and_then(|price| t.cost(price)) {
            Some(cost) => *self.cost.get_or_insert(0) += cost,
            None => self.unpriced += 1,
        }
    }

    fn summary(&self) -> String {
        let number = |n: Option<u64>| n.map_or_else(|| "N/A".to_owned(), |v| v.to_string());
        let (total, input, cached, output) =
            (number(self.total), number(self.input), number(self.cached), number(self.output));
        let mut fee = self.cost.map_or_else(
            || "N/A".to_owned(),
            |cost| {
                let scale = crate::usage::COST_PER_DOLLAR;
                format!("${}.{:08}", cost / scale, cost % scale)
            },
        );
        if self.unpriced > 0 && self.cost.is_some() {
            fee.push_str(tr!(" (partial)", "（部分）"));
        }
        let calls = self.calls;
        let mut line = trf!(
            "requests {calls} · {total} tokens (in {input}, cached {cached}, out {output}) · est. USD {fee}",
            "{calls} 次請求 · {total} tokens（輸入 {input}，快取 {cached}，輸出 {output}）· 預估 USD {fee}"
        );
        if self.missing > 0 {
            line.push_str(tr!(" · incomplete usage", " · 用量不完整"));
        }
        line
    }
}

pub(super) fn interactive(home: &Path, session: Option<&str>, command: &str, args: &str) -> anyhow::Result<String> {
    let current = || session.context(tr!("Select a conversation first.", "請先選擇對話。"));
    match (command, args.trim()) {
        ("/context", "") => last_context(home, current()?),
        ("/cost", "") | ("/usage", "") => report(home, Some(current()?), ""),
        ("/usage", scope) => report(home, None, scope),
        _ => bail!(tr!("Unexpected argument", "多餘的參數")),
    }
}

/// Which records a report covers, and how it breaks them down.
#[derive(Clone, Copy)]
enum Scope {
    All,
    Today,
    Week,
    Month,
    Models,
}

pub(super) fn report(home: &Path, session: Option<&str>, scope: &str) -> anyhow::Result<String> {
    let scope = match scope {
        "" | "all" => Scope::All,
        "today" => Scope::Today,
        "week" => Scope::Week,
        "month" => Scope::Month,
        "models" => Scope::Models,
        _ => bail!("usage [today|week|month|models|all]"),
    };
    report_on(home, session, scope, Local::now().date_naive())
}

fn report_on(home: &Path, session: Option<&str>, scope: Scope, today: NaiveDate) -> anyhow::Result<String> {
    let since = match scope {
        Scope::Today => Some(today),
        Scope::Week => today.checked_sub_days(Days::new(6)),
        Scope::Month => today.with_day(1),
        Scope::All | Scope::Models => None,
    };
    let first_month = since.map(|start| start.format("%Y-%m").to_string());
    let mut total = Totals::default();
    let mut models = BTreeMap::<String, Totals>::new();
    let mut days = BTreeMap::<NaiveDate, Totals>::new();
    let (mut tools, mut damaged) = (0u64, 0);
    for (month, path) in months(home)? {
        if first_month.as_ref().is_some_and(|first| month < *first) {
            continue;
        }
        damaged += read(&path, |row| {
            let day = row.at.date_naive();
            if session.is_some_and(|id| row.session != id) || since.is_some_and(|start| day < start) {
                return;
            }
            tools += row.tools;
            for request in &row.requests {
                total.add(request);
                match scope {
                    Scope::Models => models.entry(request.model.clone()).or_default().add(request),
                    Scope::Week | Scope::Month => days.entry(day).or_default().add(request),
                    Scope::All | Scope::Today => {}
                }
            }
        })?;
    }
    let mut lines = Vec::new();
    if total.calls == 0 {
        lines.push(no_records());
    } else {
        let stats = total.summary();
        lines.push(trf!("{stats} · tools {tools}", "{stats} · {tools} 次工具呼叫"));
        for (key, by_model) in models {
            lines.push(format!("  {key} · {}", by_model.summary()));
        }
        for (day, daily) in days {
            lines.push(format!("  {day} · {}", daily.summary()));
        }
    }
    if damaged != 0 {
        lines.push(trf!("Damaged records skipped: {damaged}", "已略過 {damaged} 筆損壞紀錄。"));
    }
    Ok(lines.join("\n"))
}

/// The size of the conversation `session`, as the latest of its turns reported it.
fn last_context(home: &Path, session: &str) -> anyhow::Result<String> {
    // Files and the lines of each are in the order of time: the newest file that has one ends the search.
    for (_, path) in months(home)?.into_iter().rev() {
        let mut latest = None;
        read(&path, |row| {
            if row.session == session
                && let Some(size) = context(&row.requests)
            {
                latest = Some(size);
            }
        })?;
        if let Some(size) = latest {
            return Ok(size);
        }
    }
    Ok(tr!("No reported context size.", "尚無上下文用量。").into())
}

/// The monthly files with the month each is named for, oldest first.
fn months(home: &Path) -> io::Result<Vec<(String, PathBuf)>> {
    let entries = match fs::read_dir(home.join("usage")) {
        Ok(entries) => entries,
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(Vec::new()),
        Err(e) => return Err(e),
    };
    let mut months = Vec::new();
    for entry in entries {
        let path = entry?.path();
        if let Some(month) = path.file_name().and_then(|s| s.to_str()).and_then(|s| s.strip_suffix(".jsonl")) {
            months.push((month.to_owned(), path));
        }
    }
    months.sort();
    Ok(months)
}

/// Show `visit` each record of a file, in the order they were written. Returns how many lines
/// were none: a crash can cut one short.
fn read(path: &Path, mut visit: impl FnMut(Record)) -> io::Result<usize> {
    let mut damaged = 0;
    for line in BufReader::new(File::open(path)?).split(b'\n') {
        match serde_json::from_slice(&line?) {
            Ok(record) => visit(record),
            Err(_) => damaged += 1,
        }
    }
    Ok(damaged)
}

fn no_records() -> String {
    tr!("No usage recorded.", "沒有用量紀錄。").into()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::Engine;
    use crate::llm::models::Price;
    use crate::usage::Tokens;
    use std::sync::Arc;

    fn sample(kind: UsageKind) -> Usage {
        Usage {
            model: "local/chat".into(),
            kind,
            window: 1000,
            price: Some(Price { cache_write: None, input: 100, output: 200, cached: Some(20) }),
            tokens: Tokens {
                cache_write: None,
                input: Some(100),
                output: Some(50),
                cached: Some(10),
                total: Some(150),
            },
        }
    }

    #[test]
    fn unknown_cost_is_distinct_from_zero_and_a_partial_total() {
        let mut totals = Totals::default();
        let mut unknown = sample(UsageKind::Subagent);
        unknown.price = None;
        totals.add(&unknown);
        assert!(totals.summary().contains("USD N/A"));
        let main = sample(UsageKind::Conversation);
        totals.add(&main);
        assert!(totals.summary().contains("$0.00019200 (partial)"));
        assert_eq!(totals.total, Some(300));
        unknown.tokens.total = Some(700);
        assert_eq!(context(&[main, unknown]).as_deref(), Some("context 150/1000 (15.0%)"));
    }

    #[test]
    fn turn_keeps_usage_separate_from_prompts_responses_and_standard_output() {
        use crate::cli::{Options, Turn};
        use crate::turn::engine::tests::ScriptedTransport;
        let home = crate::test_temp::path("private");
        fs::create_dir_all(&home).unwrap();
        fs::write(home.join("models.toml"), "[providers.test]\nbase_url='http://localhost/v1'\napi_key='secret-key'\n[[providers.test.models]]\nid='chat'\nprice={input=20,output=40}\n").unwrap();
        let response = "data: {\"choices\":[{\"delta\":{\"content\":\"secret-answer\"}}],\"usage\":{\"prompt_tokens\":10,\"completion_tokens\":5}}\n\ndata: [DONE]\n";
        let engine = Engine::in_folder(&home).with_transport(Arc::new(ScriptedTransport::new(vec![response.into()])));
        let request =
            crate::Request { prompt: "secret-question".into(), workspace: Some(home.clone()), ..Default::default() };
        let mut out = Vec::new();
        let mut notes = Vec::new();
        let options = Options { home: Some(home.clone()), ..Default::default() };
        let turn = Turn { engine: &engine, options: &options, request, skill: None };
        let ended = turn.run(&mut Default::default(), None, &mut out, &mut notes).unwrap();
        assert!(!ended.failed);
        assert_eq!(out, b"secret-answer\n");
        assert!(String::from_utf8(notes).unwrap().contains("USD $0.00000400"));
        let path = fs::read_dir(home.join("usage")).unwrap().next().unwrap().unwrap().path();
        let text = fs::read_to_string(path).unwrap();
        assert!(!text.contains("secret"));
        let record = serde_json::from_str::<Record>(&text).unwrap();
        assert_eq!(Some(record.session), ended.session);
        assert_eq!(record.requests.len(), 1);
    }

    #[test]
    fn history_uses_local_calendar_dates_and_the_original_price_offline() {
        let home = crate::test_temp::path("history");
        let today = NaiveDate::from_ymd_opt(2026, 1, 2).unwrap();
        for (day, session, kind) in [
            ("2025-12-26", "root", UsageKind::Conversation),
            ("2025-12-27", "root", UsageKind::Conversation),
            ("2026-01-01", "root", UsageKind::Compaction),
            ("2026-01-02", "other", UsageKind::Subagent),
        ] {
            let mut used = sample(kind);
            if session == "other" {
                used.model = "local/other".into();
            }
            Record {
                at: format!("{day}T00:00:00+08:00").parse().unwrap(),
                session: session.into(),
                elapsed_ms: 1,
                tools: 2,
                requests: vec![used],
            }
            .append(&home)
            .unwrap();
        }
        let on = |scope| report_on(&home, None, scope, today).unwrap();
        assert!(on(Scope::Today).contains("requests 1"));
        assert!(on(Scope::Month).contains("requests 2"));
        assert!(on(Scope::Week).contains("requests 3"));
        assert!(on(Scope::Week).contains("2025-12-27"));
        assert!(!on(Scope::Week).contains("2025-12-26"));
        assert!(on(Scope::Models).contains("local/chat · requests 3"));
        assert!(on(Scope::All).contains("$0.00076800"));
        assert!(interactive(&home, Some("root"), "/cost", "").unwrap().contains("requests 3"));
        assert!(interactive(&home, Some("root"), "/context", "").unwrap().contains("15.0%"));
        assert_eq!(report_on(&home, Some("fork"), Scope::All, today).unwrap(), no_records());
        assert!(interactive(&home, Some("fork"), "/context", "").unwrap().contains("No reported context size"));
        // The context size is no scope of a report.
        assert!(report(&home, Some("root"), "context").is_err());
        assert!(report(&home, None, "typo").is_err());
        let command =
            crate::cli::parse(["--home", home.to_str().unwrap(), "--usage", "models"].map(String::from)).unwrap();
        let mut out = Vec::new();
        assert_eq!(crate::cli::run(command, &mut &b""[..], &mut out, &mut Vec::new()).unwrap(), 0);
        assert_eq!(String::from_utf8(out).unwrap().trim(), on(Scope::Models));
    }

    #[test]
    fn writers_at_the_same_time_keep_whole_lines_and_a_damaged_line_is_passed_over() {
        let home = crate::test_temp::path("meter");
        let path = home.join("usage/2026-04.jsonl");
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(&path, "broken\n").unwrap();
        std::thread::scope(|scope| {
            for _ in 0..6 {
                scope.spawn(|| {
                    Record {
                        at: "2026-04-01T00:00:00+08:00".parse().unwrap(),
                        session: "one".into(),
                        elapsed_ms: 5,
                        tools: 1,
                        requests: vec![sample(UsageKind::Compaction)],
                    }
                    .append(&home)
                    .unwrap()
                });
            }
        });
        let text = fs::read_to_string(path).unwrap();
        assert_eq!(text.lines().skip(1).filter(|line| serde_json::from_str::<Record>(line).is_ok()).count(), 6);
        assert!(report(&home, None, "").unwrap().contains("Damaged records skipped: 1"));
    }
}
