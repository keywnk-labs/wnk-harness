//! The keyboard of a terminal, read on one thread for the lifetime of the process, and what is
//! typed at it for a turn. A pipe has no keyboard: it is read once, for its prompt.
//!
//! One thread waits for both a line and what the turn sends, or what is found for the turn
//! before it runs. It sleeps until one of them arrives: each wakes it after it sends.

use std::cell::Cell;
use std::collections::VecDeque;
use std::io::{self, BufRead, Write};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, mpsc};
use std::thread::Thread;
use std::time::Instant;

use crate::{Cancel, Event, Sink, TurnHandle};

struct Line {
    text: String,
    approval: u64,
}

pub(super) struct Keyboard {
    lines: mpsc::Receiver<io::Result<Line>>,
    // A reply is valid only for the question visible when the line was submitted.
    visible: Arc<AtomicU64>,
    asked: Cell<u64>,
}

impl Keyboard {
    /// Read `reader` on a thread of its own, for the thread that calls this: each line wakes it.
    pub fn start(reader: impl BufRead + Send + 'static) -> Self {
        let (tx, lines) = mpsc::sync_channel(32);
        let visible = Arc::new(AtomicU64::new(0));
        let approval = visible.clone();
        let waiter = std::thread::current();
        std::thread::spawn(move || {
            for line in reader.lines() {
                let line = line.map(|text| Line { text, approval: approval.load(Ordering::SeqCst) });
                let failed = line.is_err();
                let gone = tx.send(line).is_err();
                waiter.unpark();
                if gone || failed {
                    break;
                }
            }
        });
        Self { lines, visible, asked: Cell::new(0) }
    }

    /// The next line for the prompt. `None`: the input ended. A reply to a question that is
    /// no longer asked is not a prompt.
    pub fn prompt(&self) -> io::Result<Option<String>> {
        while let Ok(line) = self.lines.recv() {
            let line = line?;
            if line.approval == 0 || answer(&line.text).is_none() {
                return Ok(Some(line.text));
            }
        }
        Ok(None)
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Grant {
    Once,
    Session,
    Deny,
}

enum Entry<T> {
    Reply(T),
    Retry(&'static str),
    Command,
}

fn answer(line: &str) -> Option<Grant> {
    match line.trim().to_ascii_lowercase().as_str() {
        "y" | "yes" => Some(Grant::Once),
        "a" => Some(Grant::Session),
        "" | "n" | "no" => Some(Grant::Deny),
        _ => None,
    }
}

/// Where a turn sends its events, and where the thread that calls this reads them. Each event
/// wakes that thread, and so does the end of a turn that says no more.
pub(super) fn events() -> (Sink, mpsc::Receiver<Event>) {
    let (items, received) = mpsc::channel();
    let report = Report { items, waiter: Waiter(std::thread::current()) };
    (Box::new(move |event| report.send(event)), received)
}

struct Report<T> {
    items: mpsc::Sender<T>,
    // Dropped after `items`, as the fields are in this order: the thread that it wakes must find the channel closed.
    waiter: Waiter,
}

impl<T> Report<T> {
    fn send(&self, item: T) {
        drop(self.items.send(item));
        self.waiter.0.unpark();
    }
}

struct Waiter(Thread);

impl Drop for Waiter {
    fn drop(&mut self) {
        self.0.unpark();
    }
}

/// What the user does about a turn, from before it runs. Its questions, and those about what is
/// connected for it, are answered here and, at a keyboard, it is given instructions and stopped.
pub(super) struct Steering<'a> {
    /// `None`: nobody is there.
    keyboard: Option<&'a Keyboard>,
    /// The turn, once it runs.
    running: Option<TurnHandle>,
    /// Stops what is done for the turn before it runs.
    preparing: Cancel,
    start: Instant,
    serial: usize,
    pending: VecDeque<(String, String)>,
    /// Instructions that were typed before the turn ran. It is given them when it starts.
    early: Vec<String>,
    pub stopped: bool,
    /// The user asked to leave the terminal.
    pub exit: bool,
    /// An instruction that came when the turn took no more input.
    pub late: Option<String>,
}

impl<'a> Steering<'a> {
    pub fn new(keyboard: Option<&'a Keyboard>) -> Self {
        Self {
            keyboard,
            running: None,
            preparing: Cancel::new(),
            start: Instant::now(),
            serial: 0,
            pending: VecDeque::new(),
            early: Vec::new(),
            stopped: false,
            exit: false,
            late: None,
        }
    }

    /// The turn runs now: what was typed for it so far is given to it.
    pub fn start(&mut self, running: TurnHandle, notes: &mut dyn Write) -> io::Result<()> {
        self.running = Some(running);
        for instruction in std::mem::take(&mut self.early) {
            self.instruct(&instruction, notes)?;
        }
        Ok(())
    }

    /// Do `work` before the turn runs, and hear the keyboard meanwhile. A stop reaches the work
    /// through what it is given, and is waited for: nothing of it goes on afterwards.
    pub fn wait<T: Send>(&mut self, notes: &mut dyn Write, work: impl FnOnce(&Cancel) -> T + Send) -> io::Result<T> {
        let cancel = self.preparing.clone();
        if self.keyboard.is_none() {
            return Ok(work(&cancel));
        }
        std::thread::scope(|scope| {
            let (items, received) = mpsc::channel();
            let report = Report { items, waiter: Waiter(std::thread::current()) };
            let stop = cancel.clone();
            scope.spawn(move || report.send(work(&stop)));
            let done = self.until(&received, notes);
            if done.is_err() {
                // The scope waits for the work, which would go on to its own end.
                cancel.cancel();
            }
            done?.ok_or_else(|| io::Error::other("the work ended without a result"))
        })
    }

    /// The next event of the turn, after what was typed before it. `None`: the turn is over.
    /// `events` are those of [`events`], made on this thread like the keyboard.
    pub fn next(&mut self, events: &mpsc::Receiver<Event>, notes: &mut dyn Write) -> io::Result<Option<Event>> {
        self.until(events, notes)
    }

    /// What `source` sends next, with each line that is typed before it dealt with. `None`: it
    /// sends no more. Its sender wakes this thread, as [`Report`] does.
    fn until<T>(&mut self, source: &mpsc::Receiver<T>, notes: &mut dyn Write) -> io::Result<Option<T>> {
        loop {
            // What is typed once the turn takes no more input is the next prompt.
            let Some(keyboard) = self.keyboard.filter(|_| !self.stopped && self.late.is_none()) else {
                return Ok(source.recv().ok());
            };
            match keyboard.lines.try_recv() {
                Ok(line) => {
                    let line = line?;
                    if line.approval == 0 {
                        self.line(line, notes)?;
                    }
                    continue;
                }
                Err(mpsc::TryRecvError::Disconnected) => return Ok(source.recv().ok()),
                Err(mpsc::TryRecvError::Empty) => {}
            }
            match source.try_recv() {
                Ok(item) => return Ok(Some(item)),
                Err(mpsc::TryRecvError::Disconnected) => return Ok(None),
                // Neither has anything. Each wakes this thread after it sends, so one that sent
                // since the two looks above ends this wait at once.
                Err(mpsc::TryRecvError::Empty) => std::thread::park(),
            }
        }
    }

    /// The answer to `ask`. `None`: the turn no longer waits for one, because it was stopped
    /// or an instruction took the place of the call.
    pub fn approve(
        &mut self,
        ask: &crate::Approval,
        remember: bool,
        notes: &mut dyn Write,
    ) -> io::Result<Option<Grant>> {
        if self.stopped || self.instructed() {
            return Ok(None);
        }
        let Some(keyboard) = self.keyboard else {
            writeln!(notes, "? {} (refused: nobody to ask; pass --yes to run tools)", ask.summary)?;
            return Ok(Some(Grant::Deny));
        };
        writeln!(notes, "? {}", ask.summary)?;
        for line in ask.detail.lines() {
            writeln!(notes, "    {line}")?;
        }
        let label = if remember {
            tr!(
                "  allow? [y/N] or [a] same tool and path or command this session: ",
                "  允許嗎？[y/N] 或 [a] 本次對話允許相同工具與路徑或指令："
            )
        } else {
            tr!("  allow? [y/N] ", "  允許嗎？[y/N] ")
        };
        self.reply(keyboard, label, remember, notes)
    }

    /// Whether the user allows what was just shown, and wants it remembered. Only a yes that is
    /// typed counts: `--yes` is about tools, and a stop or an instruction is no answer.
    pub fn allow(&mut self, notes: &mut dyn Write) -> io::Result<bool> {
        let Some(keyboard) = self.keyboard.filter(|_| !self.stopped && !self.instructed()) else { return Ok(false) };
        let label = tr!("  allow and remember? [y/N] ", "  允許並記住嗎？[y/N] ");
        Ok(self.reply(keyboard, label, false, notes)? == Some(Grant::Once))
    }

    /// Ask with `label`, and take the answer that is typed once the question shows. `None`: the
    /// turn was stopped or given an instruction meanwhile.
    fn reply(
        &mut self,
        keyboard: &Keyboard,
        label: &str,
        remember: bool,
        notes: &mut dyn Write,
    ) -> io::Result<Option<Grant>> {
        self.read_reply(keyboard, label, notes, Grant::Deny, |text| match answer(text) {
            Some(Grant::Session) if !remember => Entry::Retry(tr!("Use y or n.", "請輸入 y 或 n。")),
            Some(allow) => Entry::Reply(allow),
            None => Entry::Command,
        })
    }

    pub fn question(&mut self, ask: &crate::Question, notes: &mut dyn Write) -> io::Result<()> {
        if self.stopped || self.instructed() {
            return Ok(());
        }
        let Some(keyboard) = self.keyboard else { return Ok(()) };
        writeln!(notes, "? {}", ask.question)?;
        for (i, choice) in ask.options.iter().enumerate() {
            writeln!(notes, "  {}. {choice}", i + 1)?;
        }
        let label = tr!("  Reply with text or a choice number (Enter skips): ", "  輸入答案或選項編號（Enter 略過）：");
        let reply = self.read_reply(keyboard, label, notes, None, |s| {
            let text = s.trim();
            if text.is_empty() {
                return Entry::Reply(None);
            }
            let text = if let Some(literal) = text.strip_prefix("/answer ") {
                literal.trim()
            } else if matches!(text.split_whitespace().next(), Some("/steer" | "/stop" | "/exit" | "/quit" | "/status"))
            {
                return Entry::Command;
            } else if !ask.options.is_empty()
                && let Ok(number) = text.parse::<usize>()
            {
                let Some(option) = number.checked_sub(1).and_then(|i| ask.options.get(i)) else {
                    return Entry::Retry(tr!(
                        "Choose a listed number or use /answer <text>.",
                        "請選擇清單中的編號或使用 /answer <文字>。"
                    ));
                };
                option.as_str()
            } else {
                text
            };
            if crate::Question::accepts(text) {
                Entry::Reply(Some(text.to_owned()))
            } else {
                Entry::Retry(tr!("Use one line of 1–4096 characters.", "請輸入 1 至 4096 個字元的單行文字。"))
            }
        })?;
        if let (Some(reply), Some(turn)) = (reply, &self.running) {
            turn.respond(&ask.id, reply.as_deref());
        }
        Ok(())
    }

    fn read_reply<T>(
        &mut self,
        keyboard: &Keyboard,
        label: &str,
        notes: &mut dyn Write,
        eof: T,
        parse: impl Fn(&str) -> Entry<T>,
    ) -> io::Result<Option<T>> {
        let id = keyboard.asked.get() + 1;
        keyboard.asked.set(id);
        keyboard.visible.store(id, Ordering::SeqCst);
        let reply = loop {
            write!(notes, "{label}")?;
            notes.flush()?;
            let Ok(line) = keyboard.lines.recv() else { break Some(eof) };
            let line = line?;
            match parse(&line.text) {
                Entry::Reply(value) if line.approval == id => break Some(value),
                Entry::Retry(hint) => writeln!(notes, "{hint}")?,
                Entry::Reply(_) => writeln!(
                    notes,
                    "{}",
                    tr!("Reply ignored. Answer the current question.", "已忽略先前輸入，請回答目前的問題。")
                )?,
                Entry::Command => {
                    self.line(line, notes)?;
                    if self.stopped || self.instructed() {
                        break None;
                    }
                }
            }
        };
        keyboard.visible.store(0, Ordering::SeqCst);
        Ok(reply)
    }

    /// An instruction waits to be applied, or to be given to a turn that does not run yet.
    fn instructed(&self) -> bool {
        !self.pending.is_empty() || !self.early.is_empty()
    }

    fn line(&mut self, line: Line, notes: &mut dyn Write) -> io::Result<()> {
        let text = line.text.trim();
        let (command, args) = text.split_once(char::is_whitespace).unwrap_or((text, ""));
        let instruction = match command {
            "/stop" | "/exit" | "/quit" if args.is_empty() => {
                self.exit = command != "/stop";
                self.stopped = true;
                match &self.running {
                    Some(running) => running.stop(),
                    None => self.preparing.cancel(),
                }
                return writeln!(notes, "{}", tr!("[Stopping]", "[正在停止]"));
            }
            "/status" if args.is_empty() => {
                let elapsed = crate::util::took(self.start.elapsed());
                let n = self.pending.len();
                let state = match self.running {
                    Some(_) => trf!("[Running · {elapsed} · pending {n}]", "[執行中 · {elapsed} · 待套用 {n}]"),
                    None => trf!("[Connecting MCP servers · {elapsed}]", "[正在連線 MCP 伺服器 · {elapsed}]"),
                };
                return writeln!(notes, "{state}");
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
        self.instruct(instruction, notes)
    }

    fn instruct(&mut self, instruction: &str, notes: &mut dyn Write) -> io::Result<()> {
        let Some(running) = &self.running else {
            self.early.push(instruction.to_owned());
            return Ok(());
        };
        self.serial += 1;
        let id = self.serial.to_string();
        if running.steer(&id, instruction) {
            writeln!(notes, "{}", trf!("[Queued #{id}]", "[已排入 #{id}]"))?;
            self.pending.push_back((id, instruction.to_owned()));
        } else {
            writeln!(
                notes,
                "{}",
                trf!("[Turn ended before input: {instruction}]", "[回合已結束，未追加：{instruction}]")
            )?;
            self.late = Some(instruction.to_owned());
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
impl Keyboard {
    /// A keyboard at which `reply` is typed once a question shows.
    pub fn replying(reply: &'static str) -> Self {
        let (tx, lines) = mpsc::channel();
        let visible = Arc::new(AtomicU64::new(0));
        let shown = visible.clone();
        std::thread::spawn(move || {
            loop {
                match shown.load(Ordering::SeqCst) {
                    0 => std::thread::sleep(std::time::Duration::from_millis(1)),
                    approval => break drop(tx.send(Ok(Line { text: reply.into(), approval }))),
                }
            }
        });
        Self { lines, visible, asked: Cell::new(0) }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::turn::engine::tests::ScriptedTransport;
    use crate::{Action, Approval, Engine, Request};
    use std::time::Duration;

    #[test]
    fn question_accepts_choices_literal_text_and_skip_even_with_yes() {
        use crate::cli::{Options, Turn};
        use crate::turn::engine::tests::{answer, scripted, tool};
        use serde_json::json;
        for (text, expected) in [
            ("2", "User answer: 二"),
            ("custom", "User answer: custom"),
            ("/answer 3", "User answer: 3"),
            ("", "skipped"),
            ("yes", "User answer: yes"),
        ] {
            let (engine, transport, request) = scripted(vec![
                tool("ask_user", json!({"question":"Choose","options":["one","二"]})),
                answer(json!({"content":"ok"}), "stop"),
            ]);
            let options = Options { home: request.workspace.clone(), yes: true, ..Default::default() };
            let turn = Turn { engine: &engine, request, options: &options, skill: None };
            let mut notes = Vec::new();
            let end = turn
                .run(&mut Default::default(), Some(&Keyboard::replying(text)), &mut Vec::new(), &mut notes)
                .unwrap();
            assert!(!end.failed && String::from_utf8_lossy(&notes).contains("2. 二"));
            let messages = engine.threads().load(&end.session.unwrap()).unwrap();
            assert!(messages[3]["content"].as_str().unwrap().contains(expected));
            assert!(transport.requests.lock().unwrap()[0]["tools"].to_string().contains("ask_user"));
        }
    }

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
        let keyboard = Keyboard { lines, visible: Default::default(), asked: Cell::new(0) };
        let ask = Approval {
            id: "a".into(),
            tool: "read".into(),
            summary: "read".into(),
            detail: String::new(),
            action: Action::Read(vec![]),
        };
        let mut steering = Steering::new(Some(&keyboard));
        steering.start(handle.clone(), &mut Vec::new()).unwrap();
        for (approval, text) in [(0, "y"), (1, "/status"), (1, "n"), (1, "y"), (2, "yes")] {
            tx.send(Ok(Line { approval, text: text.into() })).unwrap();
        }
        drop(tx);
        let mut notes = Vec::new();
        assert_eq!(steering.approve(&ask, false, &mut notes).unwrap(), Some(Grant::Deny));
        assert_eq!(steering.approve(&ask, false, &mut notes).unwrap(), Some(Grant::Once));
        assert_eq!(steering.approve(&ask, false, &mut notes).unwrap(), Some(Grant::Deny));
        let notes = String::from_utf8(notes).unwrap();
        assert_eq!(notes.matches("Reply ignored").count(), 2);
        assert!(notes.contains("Running"));
        handle.stop();
        for _ in wait {}
    }

    #[test]
    fn steering_while_waiting_takes_the_place_of_the_call_and_confirms_only_after_append() {
        let (engine, req, transport) = fixture();
        let (sink, rx) = events();
        let handle = engine.start(req, sink);
        let recv = || rx.recv_timeout(Duration::from_secs(5)).unwrap();
        let Event::Started { session, .. } = recv() else { panic!() };
        assert!(matches!(recv(), Event::Usage(_)));
        let Event::NeedsApproval(ask) = recv() else { panic!() };
        let keyboard = Keyboard::start(&b"/steer explain instead\n"[..]);
        let mut steering = Steering::new(Some(&keyboard));
        let mut notes = Vec::new();
        steering.start(handle.clone(), &mut notes).unwrap();
        assert_eq!(steering.approve(&ask, false, &mut notes).unwrap(), None);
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
        // What comes too late is kept as it was typed, never read as a command of the prompt.
        steering.line(Line { text: "/steer /rollback".into(), approval: 0 }, &mut notes).unwrap();
        assert_eq!(steering.late.as_deref(), Some("/rollback"));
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
        let keyboard = Keyboard::start(&b"/stop\nnext prompt\n"[..]);
        let mut steering = Steering::new(Some(&keyboard));
        steering.start(handle, &mut Vec::new()).unwrap();
        assert_eq!(steering.approve(&ask, false, &mut Vec::new()).unwrap(), None);
        assert!(steering.stopped && !steering.exit);
        assert_eq!(rx.recv_timeout(Duration::from_secs(5)), Err(mpsc::RecvTimeoutError::Disconnected));
        assert_eq!(keyboard.prompt().unwrap().as_deref(), Some("next prompt"));
    }

    #[test]
    fn before_the_turn_runs_a_stop_ends_the_work_for_it_and_an_instruction_waits_for_it() {
        let (engine, request, _) = fixture();
        // Each line is typed after a while: the first during the work, the second at the question.
        let keyboard = Keyboard::start(io::BufReader::new(Late(b"explain first\n")));
        let mut steering = Steering::new(Some(&keyboard));
        let mut notes = Vec::new();
        // The work goes on to its end, long enough for the line: an instruction is not a stop.
        let worked = steering.wait(&mut notes, |cancel| {
            std::thread::sleep(Duration::from_millis(300));
            cancel.is_cancelled()
        });
        assert!(!worked.unwrap());
        assert!(!steering.allow(&mut notes).unwrap(), "an instruction is no yes to a question");
        assert!(notes.is_empty());
        let (sink, received) = events();
        steering.start(engine.start(request, sink), &mut notes).unwrap();
        assert!(String::from_utf8_lossy(&notes).contains("Queued #1"));
        while steering
            .next(&received, &mut notes)
            .unwrap()
            .is_some_and(|event| !matches!(event, Event::NeedsApproval(_)))
        {}

        let keyboard = Keyboard::start(io::BufReader::new(Late(b"/stop\n")));
        let mut steering = Steering::new(Some(&keyboard));
        let stopped = steering.wait(&mut Vec::new(), |cancel| {
            while !cancel.is_cancelled() {
                std::thread::sleep(Duration::from_millis(5));
            }
            true
        });
        assert!(stopped.unwrap() && steering.stopped && !steering.exit);
    }

    /// Input that is typed after a while.
    struct Late(&'static [u8]);

    impl io::Read for Late {
        fn read(&mut self, buffer: &mut [u8]) -> io::Result<usize> {
            std::thread::sleep(Duration::from_millis(100));
            let n = self.0.len().min(buffer.len());
            buffer[..n].copy_from_slice(&self.0[..n]);
            self.0 = &self.0[n..];
            Ok(n)
        }
    }

    #[test]
    fn a_wait_with_nothing_to_read_ends_with_a_line_and_with_the_end_of_the_turn() {
        // On a thread of its own: a wait that nothing ends fails the test and does not hang it.
        let (done, finished) = mpsc::channel();
        std::thread::spawn(move || {
            let (engine, request, _) = fixture();
            let (sink, received) = events();
            let handle = engine.start(request, sink);
            // The keyboard delay measures an idle wait, not the time it takes
            // to start a worker and prepare the project on a busy machine.
            let asked = received.iter().find(|event| matches!(event, Event::NeedsApproval(_)));
            assert!(asked.is_some());
            let keyboard = Keyboard::start(io::BufReader::new(Late(b"/stop\n")));
            let mut steering = Steering::new(Some(&keyboard));
            steering.start(handle, &mut Vec::new()).unwrap();
            let after = steering.next(&received, &mut Vec::new()).unwrap();
            // A turn that is gone without a last event, and a keyboard at which nothing is typed.
            let (_open, lines) = mpsc::channel();
            let silent = Keyboard { lines, visible: Default::default(), asked: Cell::new(0) };
            let (sink, received) = events();
            std::thread::spawn(move || {
                std::thread::sleep(Duration::from_millis(100));
                drop(sink);
            });
            let gone = Steering::new(Some(&silent)).next(&received, &mut Vec::new()).unwrap();
            done.send((after, steering.stopped, gone)).unwrap();
        });
        let (after, stopped, gone) = finished.recv_timeout(Duration::from_secs(5)).expect("nothing ended the wait");
        assert!(stopped);
        assert_eq!(after, None);
        assert_eq!(gone, None);
    }
}
