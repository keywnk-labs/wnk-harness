//! The model may ask for a missing decision. A reply is conversation data,
//! never a command, a permission, or instructions for an already proposed call.
use anyhow::ensure;
use serde::Deserialize;
use serde_json::{Value, json};

/// A single question for the user. A host may present the suggested options
/// or accept a free-form answer. Send the answer text to [`crate::TurnHandle::respond`].
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Question {
    pub id: String,
    pub question: String,
    pub options: Vec<String>,
}

pub(super) fn schema() -> Value {
    json!({"type":"function","function":{
        "name":"ask_user",
        "description":"Ask one necessary clarification before acting. Call alone. Never ask for secrets or tool approval. The user can reply with free text or skip.",
        "parameters":{"type":"object","required":["question"],"additionalProperties":false,
            "properties":{
                "question":{"type":"string","minLength":1,"maxLength":500},
                "options":{"type":"array","maxItems":8,"uniqueItems":true,
                    "items":{"type":"string","minLength":1,"maxLength":160}}
            }}
    }})
}

impl Question {
    pub(super) fn parse(id: String, args: Value) -> anyhow::Result<Self> {
        #[derive(Deserialize)]
        #[serde(deny_unknown_fields)]
        struct Args {
            question: String,
            #[serde(default)]
            options: Vec<String>,
        }
        let Args { question, options } = serde_json::from_value(args)?;
        let valid = |value: &str, max| {
            !value.trim().is_empty() && value.chars().count() <= max && !value.contains(char::is_control)
        };
        ensure!(valid(&question, 500), "Use one question of 1 to 500 characters on one line");
        let options: Vec<_> = options.iter().map(|s| s.trim().to_owned()).collect();
        ensure!(
            options.len() <= 8 && options.iter().enumerate().all(|(i, s)| valid(s, 160) && !options[..i].contains(s)),
            "Provide at most eight distinct short options"
        );
        Ok(Self { id, question: question.trim().to_owned(), options })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        Event,
        turn::engine::tests::{answer, scripted, tool},
    };
    use std::{sync::mpsc, time::Duration};

    #[test]
    fn a_question_is_one_line_with_distinct_options() {
        for args in [
            json!({"question":" "}),
            json!({"question":"why\n?"}),
            json!({"question":"?","options":["a"," a "]}),
            json!({"question":"?","options":[""]}),
        ] {
            assert!(Question::parse("q".into(), args).is_err());
        }
    }

    #[test]
    fn answers_are_scoped_and_cannot_approve_the_rest_of_a_batch() {
        let batch = json!({"tool_calls":[
            {"index":0,"id":"a","function":{"name":"write","arguments":json!({"path":"never","content":"no"}).to_string()}},
            {"index":1,"id":"b","function":{"name":"ask_user","arguments":json!({"question":"Which engine?","options":["SQLite","Postgres"]}).to_string()}}
        ]});
        let (engine, transport, req) =
            scripted(vec![answer(batch, "tool_calls"), answer(json!({"content":"done"}), "stop")]);
        let (tx, rx) = mpsc::channel();
        let handle = engine.with_user_input(true).start(req, Box::new(move |ev| drop(tx.send(ev))));
        loop {
            match rx.recv_timeout(Duration::from_secs(5)).unwrap() {
                Event::NeedsInput(q) => {
                    assert_eq!(q.options, ["SQLite", "Postgres"]);
                    handle.answer(&q.id, true);
                    assert!(!handle.respond("wrong", Some("yes")));
                    assert!(!handle.respond(&q.id, Some(" ")));
                    assert!(handle.respond(&q.id, Some("other,\nin two lines")));
                    assert!(!handle.respond(&q.id, Some("duplicate")));
                }
                Event::NeedsApproval(_) | Event::Failed(_) => panic!("unexpected execution"),
                Event::Done { .. } => break,
                _ => {}
            }
        }
        let sent = transport.requests.lock().unwrap();
        // The call beside the question is told why it did not run, and the user gave no new instruction.
        assert_eq!(sent[1]["messages"][3]["content"], crate::turn::threads::BESIDE_QUESTION);
        assert_eq!(sent[1]["messages"][4]["content"], "User answer: other,\nin two lines");
    }

    #[test]
    fn stop_and_steering_both_wake_a_waiting_question() {
        for stop in [true, false] {
            let (engine, transport, req) = scripted(vec![
                tool("ask_user", json!({"question":"Which?"})),
                answer(json!({"content":"done"}), "stop"),
            ]);
            let (tx, rx) = mpsc::channel();
            let handle = engine.with_user_input(true).start(req, Box::new(move |e| drop(tx.send(e))));
            let mut asked = false;
            while let Ok(event) = rx.recv_timeout(Duration::from_secs(5)) {
                if let Event::NeedsInput(q) = event {
                    asked = true;
                    if stop {
                        handle.stop()
                    } else {
                        assert!(handle.steer("1", "change task"))
                    }
                    assert!(!handle.respond(&q.id, Some("late")));
                }
            }
            assert!(asked);
            assert!(matches!(rx.try_recv(), Err(mpsc::TryRecvError::Disconnected)));
            let sent = transport.requests.lock().unwrap();
            if stop {
                assert_eq!(sent.len(), 1)
            } else {
                assert!(sent[1]["messages"].to_string().contains("change task"))
            };
        }
    }
}
