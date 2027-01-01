//! MCP discovery precedes the engine handle. Keep a single reader, including for launch prompts.

use super::{Keyboard, Line, Steering, Waiter, answer};
use crate::Cancel;
use std::io::{self, Write};
use std::sync::{atomic::Ordering, mpsc};

#[derive(Default)]
pub(crate) struct Connecting<'a> {
    keyboard: Option<&'a Keyboard>,
    pending: Vec<Line>,
    pub stopped: bool,
    pub exit: bool,
}

impl<'a> Connecting<'a> {
    pub fn new(keyboard: Option<&'a Keyboard>) -> Self {
        Self { keyboard, ..Default::default() }
    }

    fn line(&mut self, line: Line, notes: &mut dyn Write) -> io::Result<()> {
        match line.text.trim() {
            "/stop" | "/exit" | "/quit" => {
                self.stopped = true;
                self.exit = line.text.trim() != "/stop";
                writeln!(notes, "{}", tr!("[Stopped]", "[已停止]"))?;
            }
            "/status" => writeln!(notes, "{}", tr!("[Connecting MCP servers]", "[正在連線 MCP 伺服器]"))?,
            text if answer(text).is_some() => writeln!(notes, "{}", tr!("Reply ignored.", "已忽略先前輸入。"))?,
            _ => self.pending.push(line),
        }
        Ok(())
    }

    /// A positive answer here permits starting this program. Tool approval is independent.
    pub fn allow(&mut self, notes: &mut dyn Write) -> io::Result<bool> {
        let Some(keyboard) = self.keyboard else { return Ok(false) };
        let id = keyboard.asked.get() + 1;
        keyboard.asked.set(id);
        write!(notes, "{}", tr!("  allow and remember? [y/N] ", "  允許並記住嗎？[y/N] "))?;
        notes.flush()?;
        keyboard.visible.store(id, Ordering::SeqCst);
        let result = loop {
            let Ok(line) = keyboard.lines.recv() else { break false };
            let line = line?;
            if line.approval == id
                && let Some(allow) = answer(&line.text)
            {
                break allow;
            }
            self.line(line, notes)?;
            if self.stopped || !self.pending.is_empty() {
                break false;
            }
        };
        keyboard.visible.store(0, Ordering::SeqCst);
        Ok(result)
    }

    /// Wake on a keyboard event or on completion. Never leave discovery running after a stop.
    pub fn wait<T: Send>(&mut self, notes: &mut dyn Write, work: impl FnOnce(&Cancel) -> T + Send) -> io::Result<T> {
        let cancel = Cancel::new();
        let Some(keyboard) = self.keyboard else { return Ok(work(&cancel)) };
        std::thread::scope(|scope| {
            let (tx, rx) = mpsc::channel();
            let waiter = Waiter(std::thread::current());
            let stop = cancel.clone();
            scope.spawn(move || {
                let _wake = waiter;
                let _ = tx.send(work(&stop));
            });
            loop {
                if self.stopped {
                    cancel.cancel();
                    return rx.recv().map_err(io::Error::other);
                }
                match keyboard.lines.try_recv() {
                    Ok(line) => {
                        if let Err(e) = line.and_then(|line| self.line(line, notes)) {
                            cancel.cancel();
                            return Err(e);
                        }
                        continue;
                    }
                    Err(mpsc::TryRecvError::Disconnected) => return rx.recv().map_err(io::Error::other),
                    Err(mpsc::TryRecvError::Empty) => {}
                }
                match rx.try_recv() {
                    Ok(result) => return Ok(result),
                    Err(mpsc::TryRecvError::Disconnected) => return Err(io::Error::other("connection worker stopped")),
                    Err(mpsc::TryRecvError::Empty) => std::thread::park(),
                }
            }
        })
    }

    pub fn forward(self, steering: &mut Steering<'_>, notes: &mut dyn Write) -> io::Result<()> {
        for line in self.pending {
            steering.line(line, notes)?;
        }
        Ok(())
    }
}
