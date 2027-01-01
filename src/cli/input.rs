//! The keyboard of a terminal, read on one thread for the lifetime of the process, and what is
//! typed at it while a turn runs. A pipe has no keyboard: it is read once, for its prompt.
//!
//! One thread waits for both a line and an event of the turn. It sleeps until one of them
//! arrives: the keyboard and the turn each wake it after they send.

mod connecting;
pub(super) use connecting::Connecting;

use std::cell::Cell;
use std::collections::VecDeque;
use std::io::{self, BufRead, Write};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, mpsc};
use std::thread::Thread;
use std::time::Instant;

use crate::{Event, Sink, TurnHandle};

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

fn answer(line: &str) -> Option<bool> {
    match line.trim().to_ascii_lowercase().as_str() {
        "y" | "yes" => Some(true),
        "" | "n" | "no" => Some(false),
        _ => None,
    }
}

/// Where a turn sends its events, and where the thread that calls this reads them. Each event
/// wakes that thread, and so does the end of a turn that says no more.
pub(super) fn events() -> (Sink, mpsc::Receiver<Event>) {
    let (events, received) = mpsc::channel();
    let report = Report { events, waiter: Waiter(std::thread::current()) };
    (Box::new(move |event| report.send(event)), received)
}

struct Report {
    events: mpsc::Sender<Event>,
    // Dropped after `events`, as the fields are in this order: the thread that it wakes must find the channel closed.
    waiter: Waiter,
}

impl Report {
    fn send(&self, event: Event) {
        drop(self.events.send(event));
        self.waiter.0.unpark();
    }
}

struct Waiter(Thread);

impl Drop for Waiter {
    fn drop(&mut self) {
        self.0.unpark();
    }
}

/// What the user does about a running turn: its questions are answered here and, at a
/// keyboard, it is given instructions and stopped.
pub(super) struct Steering<'a> {
    /// `None`: nobody is there.
    keyboard: Option<&'a Keyboard>,
    /// Every tool runs without a question.
    yes: bool,
    running: TurnHandle,
    start: Instant,
    serial: usize,
    pending: VecDeque<(String, String)>,
    pub stopped: bool,
    /// The user asked to leave the terminal.
    pub exit: bool,
    /// An instruction that came when the turn took no more input.
    pub late: Option<String>,
}

impl<'a> Steering<'a> {
    pub fn new(keyboard: Option<&'a Keyboard>, yes: bool, running: TurnHandle) -> Self {
        Self {
            keyboard,
            yes,
            running,
            start: Instant::now(),
            serial: 0,
            pending: VecDeque::new(),
            stopped: false,
            exit: false,
            late: None,
        }
    }

    /// The next event of the turn, after what was typed before it. `None`: the turn is over.
    /// `events` are those of [`events`], made on this thread like the keyboard.
    pub fn next(&mut self, events: &mpsc::Receiver<Event>, notes: &mut dyn Write) -> io::Result<Option<Event>> {
        loop {
            // What is typed once the turn takes no more input is the next prompt.
            let Some(keyboard) = self.keyboard.filter(|_| !self.stopped && self.late.is_none()) else {
                return Ok(events.recv().ok());
            };
            match keyboard.lines.try_recv() {
                Ok(line) => {
                    self.line(line?, notes)?;
                    continue;
                }
                Err(mpsc::TryRecvError::Disconnected) => return Ok(events.recv().ok()),
                Err(mpsc::TryRecvError::Empty) => {}
            }
            match events.try_recv() {
                Ok(event) => return Ok(Some(event)),
                Err(mpsc::TryRecvError::Disconnected) => return Ok(None),
                // Neither has anything. Each wakes this thread after it sends, so one that sent
                // since the two looks above ends this wait at once.
                Err(mpsc::TryRecvError::Empty) => std::thread::park(),
            }
        }
    }

    /// The answer to `ask`. `None`: the turn no longer waits for one, because it was stopped
    /// or an instruction took the place of the call.
    pub fn approve(&mut self, ask: &crate::Approval, notes: &mut dyn Write) -> io::Result<Option<bool>> {
        if self.stopped || !self.pending.is_empty() {
            return Ok(None);
        }
        if self.yes {
            return Ok(Some(true));
        }
        let Some(keyboard) = self.keyboard else {
            writeln!(notes, "? {} (refused: nobody to ask; pass --yes to run tools)", ask.summary)?;
            return Ok(Some(false));
        };
        writeln!(notes, "? {}", ask.summary)?;
        for line in ask.detail.lines() {
            writeln!(notes, "    {line}")?;
        }
        let id = keyboard.asked.get() + 1;
        keyboard.asked.set(id);
        keyboard.visible.store(id, Ordering::SeqCst);
        let reply = loop {
            write!(notes, "  allow? [y/N] ")?;
            notes.flush()?;
            let Ok(line) = keyboard.lines.recv() else { break Some(false) };
            let line = line?;
            match answer(&line.text) {
                Some(allow) if line.approval == id => break Some(allow),
                Some(_) => writeln!(
                    notes,
                    "{}",
                    tr!("Reply ignored. Answer the current question.", "已忽略先前輸入，請回答目前的問題。")
                )?,
                None => {
                    self.line(line, notes)?;
                    if self.stopped || !self.pending.is_empty() {
                        break None;
                    }
                }
            }
        };
        keyboard.visible.store(0, Ordering::SeqCst);
        Ok(reply)
    }

    fn line(&mut self, line: Line, notes: &mut dyn Write) -> io::Result<()> {
        let text = line.text.trim();
        let (command, args) = text.split_once(char::is_whitespace).unwrap_or((text, ""));
        let instruction = match command {
            "/stop" | "/exit" | "/quit" if args.is_empty() => {
                self.exit = command != "/stop";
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
        let mut steering = Steering::new(Some(&keyboard), false, handle.clone());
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
        let (sink, rx) = events();
        let handle = engine.start(req, sink);
        let recv = || rx.recv_timeout(Duration::from_secs(5)).unwrap();
        let Event::Started { session, .. } = recv() else { panic!() };
        assert!(matches!(recv(), Event::Usage(_)));
        let Event::NeedsApproval(ask) = recv() else { panic!() };
        let keyboard = Keyboard::start(&b"/steer explain instead\n"[..]);
        let mut steering = Steering::new(Some(&keyboard), false, handle.clone());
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
        let mut steering = Steering::new(Some(&keyboard), false, handle);
        assert_eq!(steering.approve(&ask, &mut Vec::new()).unwrap(), None);
        assert!(steering.stopped && !steering.exit);
        assert_eq!(rx.recv_timeout(Duration::from_secs(5)), Err(mpsc::RecvTimeoutError::Disconnected));
        assert_eq!(keyboard.prompt().unwrap().as_deref(), Some("next prompt"));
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
            // The turn asks and then says nothing, and nothing is typed yet.
            let keyboard = Keyboard::start(io::BufReader::new(Late(b"/stop\n")));
            let mut steering = Steering::new(Some(&keyboard), false, handle.clone());
            let mut seen = Vec::new();
            while let Some(event) = steering.next(&received, &mut Vec::new()).unwrap() {
                seen.push(event);
            }
            // A turn that is gone without a last event, and a keyboard at which nothing is typed.
            let (_open, lines) = mpsc::channel();
            let silent = Keyboard { lines, visible: Default::default(), asked: Cell::new(0) };
            let (sink, received) = events();
            std::thread::spawn(move || {
                std::thread::sleep(Duration::from_millis(100));
                drop(sink);
            });
            let gone = Steering::new(Some(&silent), false, handle).next(&received, &mut Vec::new()).unwrap();
            done.send((seen, steering.stopped, gone)).unwrap();
        });
        let (seen, stopped, gone) = finished.recv_timeout(Duration::from_secs(5)).expect("nothing ended the wait");
        assert!(matches!(seen.last(), Some(Event::NeedsApproval(_))) && stopped, "{seen:?}");
        assert_eq!(gone, None);
    }
}
