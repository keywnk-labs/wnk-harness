//! Local CLI accounting. Keep the price that applied to each call so changes
//! to models.toml cannot reprice earlier conversations.

use std::fs::{self, File};
use std::io::{self, Read, Seek, SeekFrom, Write};
use std::path::Path;
use std::sync::{Arc, Mutex};
use std::time::Instant;

use chrono::Local;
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
        let line = trf!(
            "[{model} · {stats} · {tools} tool calls{context}]",
            "[{model} · {stats} · {tools} 次工具呼叫{context}]"
        );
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
            "{calls} requests · {total} tokens (in {input}, cached {cached}, out {output}) · est. USD {fee}",
            "{calls} 次請求 · {total} tokens（輸入 {input}，快取 {cached}，輸出 {output}）· 預估 USD {fee}"
        );
        if self.missing > 0 {
            line.push_str(tr!(" · incomplete usage", " · 用量不完整"));
        }
        line
    }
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
        let turn = Turn { engine: &engine, request, thinking: false, home: Some(&home) };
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
    }
}
