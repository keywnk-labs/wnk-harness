//! The CLI process owns one terminal reader for its lifetime. Borrowed inputs
//! and pipes keep their synchronous behavior, so they never read ahead.

use std::collections::VecDeque;
use std::io::{self, BufRead, Write};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, mpsc};
use std::time::{Duration, Instant};

use super::Asking;
use crate::{Event, TurnHandle};

pub(super) enum Input<'a> {
    Borrowed(&'a mut dyn BufRead),
    Live(Keyboard),
}

impl Input<'_> {
    pub fn prompt(&mut self) -> io::Result<Option<String>> {
        match self {
            Self::Borrowed(reader) => {
                let mut line = String::new();
                Ok((reader.read_line(&mut line)? != 0).then_some(line))
            }
            Self::Live(keyboard) => keyboard.prompt(),
        }
    }

    pub fn controls(&mut self, yes: bool, terminal: bool) -> Controls<'_> {
        match self {
            Self::Borrowed(reader) => Controls::Direct(super::asking(yes, terminal, *reader)),
            Self::Live(keyboard) => Controls::Live { keyboard, yes },
        }
    }
}

pub(super) enum Controls<'a> {
    Direct(Asking<'a>),
    Live { keyboard: &'a mut Keyboard, yes: bool },
}

impl<'a> From<Asking<'a>> for Controls<'a> {
    fn from(asking: Asking<'a>) -> Self {
        Self::Direct(asking)
    }
}

struct Line {
    text: String,
    approval: u64,
}

pub(super) struct Keyboard {
    lines: mpsc::Receiver<io::Result<Line>>,
    // A reply is valid only for the question visible when the line was submitted.
    visible: Arc<AtomicU64>,
    serial: u64,
    next: Option<String>,
    exit: bool,
}

impl Keyboard {
    pub fn start(reader: impl BufRead + Send + 'static) -> Self {
        let (tx, lines) = mpsc::sync_channel(32);
        let visible = Arc::new(AtomicU64::new(0));
        let approval = visible.clone();
        std::thread::spawn(move || {
            for line in reader.lines() {
                let line = line.map(|text| Line { text, approval: approval.load(Ordering::SeqCst) });
                let failed = line.is_err();
                if tx.send(line).is_err() || failed {
                    break;
                }
            }
        });
        Self { lines, visible, serial: 0, next: None, exit: false }
    }

    fn prompt(&mut self) -> io::Result<Option<String>> {
        if self.exit {
            return Ok(None);
        }
        if let Some(line) = self.next.take() {
            return Ok(Some(line));
        }
        while let Ok(line) = self.lines.recv() {
            let line = line?;
            if line.approval == 0 || answer(&line.text).is_none() {
                return Ok(Some(line.text));
            }
        }
        Ok(None)
    }
}

fn answer(line: &str) -> Option<bool> {
    match line.trim().to_ascii_lowercase().as_str() {
        "y" | "yes" => Some(true),
        "" | "n" | "no" => Some(false),
        _ => None,
    }
}

pub(super) struct Steering<'a> {
    controls: Controls<'a>,
    running: TurnHandle,
    start: Instant,
    serial: usize,
    pending: VecDeque<(String, String)>,
    pub stopped: bool,
}

impl<'a> Steering<'a> {
    pub fn new(controls: Controls<'a>, running: TurnHandle) -> Self {
        Self { controls, running, start: Instant::now(), serial: 0, pending: VecDeque::new(), stopped: false }
    }

    pub fn next(&mut self, events: &mpsc::Receiver<Event>, notes: &mut dyn Write) -> io::Result<Option<Event>> {
        loop {
            let Controls::Live { keyboard, .. } = &mut self.controls else { return Ok(events.recv().ok()) };
            if self.stopped || keyboard.next.is_some() {
                return Ok(events.recv().ok());
            }
            match keyboard.lines.try_recv() {
                Ok(line) => self.line(line?, notes)?,
                Err(mpsc::TryRecvError::Disconnected) => return Ok(events.recv().ok()),
                Err(mpsc::TryRecvError::Empty) => {}
            }
            match events.recv_timeout(Duration::from_millis(20)) {
                Ok(event) => return Ok(Some(event)),
                Err(mpsc::RecvTimeoutError::Disconnected) => return Ok(None),
                Err(mpsc::RecvTimeoutError::Timeout) => {}
            }
        }
    }

    /// The answer to `ask`. `None`: the turn no longer waits for one, because it was stopped
    /// or an instruction took the place of the call.
    pub fn approve(&mut self, ask: &crate::Approval, notes: &mut dyn Write) -> io::Result<Option<bool>> {
        if self.stopped || !self.pending.is_empty() {
            return Ok(None);
        }
        match &mut self.controls {
            Controls::Direct(Asking::Yes) | Controls::Live { yes: true, .. } => return Ok(Some(true)),
            Controls::Direct(Asking::Nobody) => {
                writeln!(notes, "? {} (refused: nobody to ask; pass --yes to run tools)", ask.summary)?;
                return Ok(Some(false));
            }
            _ => {}
        }
        writeln!(notes, "? {}", ask.summary)?;
        for line in ask.detail.lines() {
            writeln!(notes, "    {line}")?;
        }
        write!(notes, "  allow? [y/N] ")?;
        notes.flush()?;
        if let Controls::Direct(Asking::Read(input)) = &mut self.controls {
            let mut line = String::new();
            input.read_line(&mut line)?;
            return Ok(Some(answer(&line) == Some(true)));
        }
        let Controls::Live { keyboard, .. } = &mut self.controls else { unreachable!() };
        keyboard.serial += 1;
        let id = keyboard.serial;
        let visible = keyboard.visible.clone();
        visible.store(id, Ordering::SeqCst);
        let result = self.wait_reply(id, notes);
        visible.store(0, Ordering::SeqCst);
        result
    }

    fn wait_reply(&mut self, id: u64, notes: &mut dyn Write) -> io::Result<Option<bool>> {
        while let Controls::Live { keyboard, .. } = &mut self.controls {
            let Ok(line) = keyboard.lines.recv() else { return Ok(Some(false)) };
            let line = line?;
            if let Some(allow) = answer(&line.text) {
                if line.approval == id {
                    return Ok(Some(allow));
                }
                writeln!(
                    notes,
                    "{}",
                    tr!("Reply ignored. Answer the current question.", "已忽略先前輸入，請回答目前的問題。")
                )?;
            } else {
                self.line(line, notes)?;
                if self.stopped || !self.pending.is_empty() {
                    return Ok(None);
                }
            }
            write!(notes, "  allow? [y/N] ")?;
            notes.flush()?;
        }
        Ok(Some(false))
    }

    fn line(&mut self, line: Line, notes: &mut dyn Write) -> io::Result<()> {
        let Controls::Live { keyboard, .. } = &mut self.controls else { return Ok(()) };
        let text = line.text.trim();
        let (command, args) = text.split_once(char::is_whitespace).unwrap_or((text, ""));
        let instruction = match command {
            "/stop" | "/exit" | "/quit" if args.is_empty() => {
                keyboard.exit = command != "/stop";
                self.stopped = true;
                self.running.stop();
                return writeln!(notes, "{}", tr!("[Stopping]", "[正在停止]"));
            }
            "/status" if args.is_empty() => {
                let elapsed = crate::util::took(self.start.elapsed());
                let n = self.pending.len();
                return writeln!(
                    notes,
                    "{}",
                    trf!("[Running · {elapsed} · pending {n}]", "[執行中 · {elapsed} · 待套用 {n}]")
                );
            }
            "/steer" if !args.trim().is_empty() => args.trim(),
            "" => return Ok(()),
            _ if command.starts_with('/') => return writeln!(notes, "/steer <text> · /status · /stop"),
            _ if answer(text).is_some() => {
                return writeln!(
                    notes,
                    "{}",
                    tr!(
                        "No pending approval. Use /steer for literal text.",
                        "沒有待核准的操作。如要追加文字請用 /steer。"
                    )
                );
            }
            _ => text,
        };
        self.serial += 1;
        let id = self.serial.to_string();
        if self.running.steer(&id, instruction) {
            writeln!(notes, "{}", trf!("[Queued #{id}]", "[已排入 #{id}]"))?;
            self.pending.push_back((id, instruction.to_owned()));
        } else {
            writeln!(
                notes,
                "{}",
                trf!("[Turn ended before input: {instruction}]", "[回合已結束，未追加：{instruction}]")
            )?;
            // Never reinterpret a late literal instruction as a local command.
            keyboard.next = Some(format!("/steer {instruction}"));
        }
        Ok(())
    }

    pub fn applied(&mut self, id: &str, notes: &mut dyn Write) -> io::Result<()> {
        if self.pending.front().is_some_and(|(key, _)| key == id) {
            self.pending.pop_front();
            writeln!(notes, "{}", trf!("[Applied #{id}]", "[已套用 #{id}]"))?;
        }
        Ok(())
    }

    pub fn finish(&self, notes: &mut dyn Write) -> io::Result<()> {
        for (id, text) in &self.pending {
            writeln!(notes, "{}", trf!("[Unconfirmed #{id}: {text}]", "[尚未確認套用 #{id}：{text}]"))?;
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::turn::engine::tests::ScriptedTransport;
    use crate::{Action, Approval, Engine, Request};

    fn fixture() -> (Engine, Request, Arc<ScriptedTransport>) {
        let home = crate::test_temp::path("keyboard");
        std::fs::create_dir_all(&home).unwrap();
        std::fs::write(
            home.join("models.toml"),
            "[providers.test]\nbase_url='http://localhost/v1'\n[[providers.test.models]]\nid='chat'\n",
        )
        .unwrap();
        let call =
            r#"data: {"choices":[{"delta":{"tool_calls":[{"id":"a","function":{"name":"list","arguments":"{}"}}]}}]}"#;
        let done = r#"data: {"choices":[{"delta":{"content":"done"}}]}"#;
        let transport = Arc::new(ScriptedTransport::new(vec![call.into(), done.into()]));
        let engine = Engine::in_folder(&home).with_transport(transport.clone());
        let request = Request { prompt: "start".into(), workspace: Some(home), ..Default::default() };
        (engine, request, transport)
    }

    #[test]
    fn approval_replies_cannot_be_reused_or_typed_in_advance() {
        let (engine, req, _) = fixture();
        let (events, wait) = mpsc::channel();
        let handle = engine.start(req, Box::new(move |event| events.send(event).unwrap()));
        let (tx, lines) = mpsc::channel();
        let mut keyboard = Keyboard { lines, visible: Default::default(), serial: 0, next: None, exit: false };
        let ask = Approval {
            id: "a".into(),
            tool: "read".into(),
            summary: "read".into(),
            detail: String::new(),
            action: Action::Read(vec![]),
        };
        let mut steering = Steering::new(Controls::Live { keyboard: &mut keyboard, yes: false }, handle.clone());
        for (approval, text) in [(0, "y"), (1, "/status"), (1, "n"), (1, "y"), (2, "yes")] {
            tx.send(Ok(Line { approval, text: text.into() })).unwrap();
        }
        drop(tx);
        let mut notes = Vec::new();
        assert_eq!(steering.approve(&ask, &mut notes).unwrap(), Some(false));
        assert_eq!(steering.approve(&ask, &mut notes).unwrap(), Some(true));
        assert_eq!(steering.approve(&ask, &mut notes).unwrap(), Some(false));
        let notes = String::from_utf8(notes).unwrap();
        assert_eq!(notes.matches("Reply ignored").count(), 2);
        assert!(notes.contains("Running"));
        handle.stop();
        for _ in wait {}
    }

    #[test]
    fn steering_while_waiting_takes_the_place_of_the_call_and_confirms_only_after_append() {
        let (engine, req, transport) = fixture();
        let (tx, rx) = mpsc::channel();
        let handle = engine.start(req, Box::new(move |event| tx.send(event).unwrap()));
        let recv = || rx.recv_timeout(Duration::from_secs(5)).unwrap();
        let Event::Started { session, .. } = recv() else { panic!() };
        assert!(matches!(recv(), Event::Usage(_)));
        let Event::NeedsApproval(ask) = recv() else { panic!() };
        let mut keyboard = Keyboard::start(&b"/steer explain instead\n"[..]);
        let mut steering = Steering::new(Controls::Live { keyboard: &mut keyboard, yes: false }, handle.clone());
        let mut notes = Vec::new();
        assert_eq!(steering.approve(&ask, &mut notes).unwrap(), None);
        assert!(String::from_utf8_lossy(&notes).contains("Queued #1"));
        assert!(!String::from_utf8_lossy(&notes).contains("Applied"));
        while let Some(event) = steering.next(&rx, &mut notes).unwrap() {
            if let Event::Steered(id) = event {
                steering.applied(&id, &mut notes).unwrap();
            }
        }
        assert!(steering.pending.is_empty());
        assert!(String::from_utf8_lossy(&notes).contains("Applied #1"));
        assert_eq!(engine.threads().turns(&session).unwrap().len(), 1);
        assert!(transport.requests.lock().unwrap()[1]["messages"].to_string().contains("explain instead"));
        steering.line(Line { text: "/steer /rollback".into(), approval: 0 }, &mut notes).unwrap();
        assert_eq!(keyboard.prompt().unwrap().as_deref(), Some("/steer /rollback"));
    }

    #[test]
    fn stop_interrupts_an_approval_without_taking_the_next_prompt() {
        let (engine, request, _) = fixture();
        let (tx, rx) = mpsc::channel();
        let handle = engine.start(request, Box::new(move |event| tx.send(event).unwrap()));
        let recv = || rx.recv_timeout(Duration::from_secs(5)).unwrap();
        assert!(matches!(recv(), Event::Started { .. }));
        assert!(matches!(recv(), Event::Usage(_)));
        let Event::NeedsApproval(ask) = recv() else { panic!() };
        let mut keyboard = Keyboard::start(&b"/stop\nnext prompt\n"[..]);
        let mut steering = Steering::new(Controls::Live { keyboard: &mut keyboard, yes: false }, handle);
        assert_eq!(steering.approve(&ask, &mut Vec::new()).unwrap(), None);
        assert!(steering.stopped);
        assert_eq!(rx.recv_timeout(Duration::from_secs(5)), Err(mpsc::RecvTimeoutError::Disconnected));
        assert_eq!(keyboard.prompt().unwrap().as_deref(), Some("next prompt"));
    }
}
