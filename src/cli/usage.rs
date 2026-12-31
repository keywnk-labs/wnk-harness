//! Local CLI accounting. Keep the price that applied to each call so changes
//! to models.toml cannot reprice earlier conversations.

use std::collections::BTreeMap;
use std::fs::{self, File};
use std::io::{self, BufRead, BufReader, Read, Seek, SeekFrom, Write};
use std::path::Path;
use std::sync::{Arc, Mutex};
use std::time::Instant;

use anyhow::{Context, bail};
use chrono::{DateTime, Datelike, Days, Local, NaiveDate};
use serde::{Deserialize, Serialize};

use crate::usage::Attempt;
use crate::util::lock;
use crate::{Engine, UsageKind};

#[derive(Serialize, Deserialize)]
struct Record {
    at: String,
    session: String,
    elapsed_ms: u64,
    tools: u64,
    requests: Vec<Attempt>,
}

impl Record {
    fn append(&self, home: &Path) -> io::Result<()> {
        let dir = home.join("usage");
        fs::create_dir_all(&dir)?;
        let path = dir.join(format!("{}.jsonl", &self.at[..7]));
        let mut file = File::options().read(true).append(true).create(true).open(path)?;
        // Other threads and CLI processes write to the same monthly file.
        file.lock()?;
        if file.metadata()?.len() != 0 {
            file.seek(SeekFrom::End(-1))?;
            let mut byte = [0];
            file.read_exact(&mut byte)?;
            if byte[0] != b'\n' {
                file.write_all(b"\n")?;
            }
        }
        let mut line = serde_json::to_vec(self)?;
        line.push(b'\n');
        file.write_all(&line)
    }
}

pub(super) struct Meter {
    start: Instant,
    requests: Arc<Mutex<Vec<Attempt>>>,
    pub tools: u64,
}

impl Meter {
    pub fn begin(engine: &Engine) -> (Self, Engine) {
        let requests = Arc::new(Mutex::new(Vec::new()));
        let collected = requests.clone();
        let prior = engine.observe.clone();
        let engine = engine.clone().with_usage_observer(move |attempt| {
            if let Some(observe) = &prior {
                observe(attempt.clone());
            }
            lock(&collected).push(attempt);
        });
        (Self { start: Instant::now(), requests, tools: 0 }, engine)
    }

    pub fn finish(self, session: &str, home: Option<&Path>, notes: &mut dyn Write) -> io::Result<()> {
        let requests = std::mem::take(&mut *lock(&self.requests));
        let Some(first) = requests.first() else { return Ok(()) };
        let mut totals = Totals::default();
        for request in &requests {
            totals.add(request);
        }
        let tools = self.tools;
        let stats = totals.summary();
        let model = &first.model;
        let context = context(&requests).map(|s| format!(" · {s}")).unwrap_or_default();
        let line =
            trf!("[{model} · {stats} · tools {tools}{context}]", "[{model} · {stats} · {tools} 次工具呼叫{context}]");
        if let Some(home) = home {
            let record = Record {
                at: Local::now().to_rfc3339(),
                session: session.to_owned(),
                elapsed_ms: self.start.elapsed().as_millis() as u64,
                tools,
                requests,
            };
            if let Err(error) = record.append(home) {
                writeln!(notes, "{}", trf!("Could not save usage: {error}", "無法儲存用量：{error}"))?;
            }
        }
        writeln!(notes, "{line}")
    }
}

fn context(requests: &[Attempt]) -> Option<String> {
    let last = requests.iter().rev().find(|r| r.kind == UsageKind::Conversation && !r.failed)?;
    let tokens = last.tokens.total?;
    let window = last.window.max(1);
    let percent = 100.0 * tokens as f64 / window as f64;
    Some(trf!("context {tokens}/{window} ({percent:.1}%)", "上下文 {tokens}/{window} ({percent:.1}%)"))
}

#[derive(Default)]
struct Totals {
    calls: usize,
    total: Option<u128>,
    input: Option<u128>,
    cached: Option<u128>,
    output: Option<u128>,
    cost: Option<u128>,
    unpriced: usize,
    missing: usize,
}

impl Totals {
    fn add(&mut self, attempt: &Attempt) {
        let t = attempt.tokens;
        let count = |sum: &mut Option<u128>, n: Option<u64>| {
            if let Some(n) = n {
                *sum.get_or_insert(0) += u128::from(n);
            }
        };
        self.calls += 1;
        count(&mut self.total, t.total);
        count(&mut self.input, t.input);
        count(&mut self.cached, t.input.zip(t.cached).map(|(i, c)| c.min(i)));
        count(&mut self.output, t.output);
        if t.total.is_none() || t.input.is_none() || t.output.is_none() {
            self.missing += 1;
        }
        if let Some(value) =
            attempt.price.and_then(|price| t.cost(price)).and_then(|v| v.checked_add(self.cost.unwrap_or_default()))
        {
            self.cost = Some(value);
        } else {
            self.unpriced += 1;
        }
    }

    fn summary(&self) -> String {
        let number = |n: Option<u128>| n.map_or_else(|| "N/A".to_owned(), |v| v.to_string());
        let (total, input, cached, output) =
            (number(self.total), number(self.input), number(self.cached), number(self.output));
        let mut fee = self.cost.map_or_else(
            || "N/A".to_owned(),
            |cost| {
                let scale = 100_000_000;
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
    let scope = match (command, args.trim()) {
        ("/context", "") => "context",
        ("/cost", "") | ("/usage", "") => "",
        ("/usage", scope) => return report(home, None, scope),
        _ => bail!(tr!("Unexpected argument", "多餘的參數")),
    };
    let id = session.context(tr!("Select a conversation first.", "請先選擇對話。"))?;
    report(home, Some(id), scope)
}

pub(super) fn report(home: &Path, session: Option<&str>, scope: &str) -> anyhow::Result<String> {
    report_on(home, session, scope, Local::now().date_naive())
}

fn report_on(home: &Path, session: Option<&str>, scope: &str, today: NaiveDate) -> anyhow::Result<String> {
    let since = match scope {
        "today" => Some(today),
        "week" => today.checked_sub_days(Days::new(6)),
        "month" => today.with_day(1),
        "" | "all" | "models" => None,
        "context" if session.is_some() => None,
        _ => bail!("usage [today|week|month|models|all]"),
    };
    let mut total = Totals::default();
    let mut models = BTreeMap::<String, Totals>::new();
    let mut days = BTreeMap::<NaiveDate, Totals>::new();
    let mut latest = None;
    let mut skipped = 0;
    let mut tools = 0u128;
    let dir = home.join("usage");
    let entries = match fs::read_dir(&dir) {
        Ok(entries) => entries,
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(no_records()),
        Err(e) => return Err(e.into()),
    };
    for entry in entries {
        let entry = entry?;
        let path = entry.path();
        let Some(month) = path.file_name().and_then(|s| s.to_str()).and_then(|s| s.strip_suffix(".jsonl")) else {
            continue;
        };
        if !entry.file_type()?.is_file()
            || month.len() != 7
            || NaiveDate::parse_from_str(&format!("{month}-01"), "%Y-%m-%d").is_err()
            || since.is_some_and(|start| month < start.format("%Y-%m").to_string().as_str())
        {
            continue;
        }
        let file = File::open(&path)?;
        file.lock_shared()?;
        for line in BufReader::new(file).split(b'\n') {
            let Ok(row) = serde_json::from_slice::<Record>(&line?) else {
                skipped += 1;
                continue;
            };
            if session.is_some_and(|id| row.session != id) {
                continue;
            }
            let Ok(at) = DateTime::parse_from_rfc3339(&row.at) else {
                skipped += 1;
                continue;
            };
            let day = at.date_naive();
            if since.is_some_and(|start| day < start || day > today) {
                continue;
            }
            tools += u128::from(row.tools);
            if scope == "context" {
                if let Some(value) = context(&row.requests)
                    && latest.as_ref().is_none_or(|(time, _)| at >= *time)
                {
                    latest = Some((at, value));
                }
                continue;
            }
            for request in &row.requests {
                total.add(request);
                match scope {
                    "models" => models.entry(request.model.clone()).or_default().add(request),
                    "week" | "month" => days.entry(day).or_default().add(request),
                    _ => {}
                }
            }
        }
    }
    let mut lines = Vec::new();
    if scope == "context" {
        lines.push(
            latest
                .map(|(_, value)| value)
                .unwrap_or_else(|| tr!("No reported context size.", "尚無上下文用量。").into()),
        );
    } else if total.calls == 0 {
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
    if skipped != 0 {
        lines.push(trf!("Damaged records skipped: {skipped}", "已略過 {skipped} 筆損壞紀錄。"));
    }
    Ok(lines.join("\n"))
}

fn no_records() -> String {
    tr!("No usage recorded.", "沒有用量紀錄。").into()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::llm::models::Price;
    use crate::usage::Tokens;

    fn sample(kind: UsageKind) -> Attempt {
        Attempt {
            model: "local/chat".into(),
            kind,
            window: 1000,
            price: Some(Price { input: 100, output: 200, cached: Some(20) }),
            tokens: Tokens { input: Some(100), output: Some(50), cached: Some(10), total: Some(150) },
            failed: false,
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
        use crate::cli::{Asking, Turn};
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
        let turn = Turn { engine: &engine, request, thinking: false, home: Some(&home), skills: None };
        let ended = turn.run(Asking::Nobody, &mut out, &mut notes).unwrap();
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
            let mut attempt = sample(kind);
            if session == "other" {
                attempt.model = "local/other".into();
            }
            Record {
                at: format!("{day}T00:00:00+08:00"),
                session: session.into(),
                elapsed_ms: 1,
                tools: 2,
                requests: vec![attempt],
            }
            .append(&home)
            .unwrap();
        }
        let report = |scope| report_on(&home, None, scope, today).unwrap();
        assert!(report("today").contains("requests 1"));
        assert!(report("month").contains("requests 2"));
        assert!(report("week").contains("requests 3"));
        assert!(report("week").contains("2025-12-27"));
        assert!(!report("week").contains("2025-12-26"));
        assert!(report("models").contains("local/chat · requests 3"));
        assert!(report("all").contains("$0.00076800"));
        assert!(interactive(&home, Some("root"), "/cost", "").unwrap().contains("requests 3"));
        assert!(interactive(&home, Some("root"), "/context", "").unwrap().contains("15.0%"));
        assert_eq!(report_on(&home, Some("fork"), "", today).unwrap(), no_records());
        assert!(report_on(&home, None, "typo", today).is_err());
        let command =
            crate::cli::parse(["--home", home.to_str().unwrap(), "--usage", "models"].map(String::from)).unwrap();
        let mut out = Vec::new();
        assert_eq!(crate::cli::run(command, false, &mut &b""[..], &mut out, &mut Vec::new()).unwrap(), 0);
        assert_eq!(String::from_utf8(out).unwrap().trim(), report("models"));
    }

    #[test]
    fn multiple_writers_preserve_records_and_recover_after_a_broken_tail() {
        let home = crate::test_temp::path("meter");
        let path = home.join("usage/2026-04.jsonl");
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(&path, "broken").unwrap();
        std::thread::scope(|scope| {
            for _ in 0..6 {
                scope.spawn(|| {
                    Record {
                        at: "2026-04-01T00:00:00+08:00".into(),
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
