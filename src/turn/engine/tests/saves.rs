//! What a turn says and sends after a tool that saves has failed.
use super::*;
use crate::tools::{ToolContext, ToolOutcome, ToolPlan};

/// Fails with the error that its call names.
struct Save;

impl AgentTool for Save {
    fn name(&self) -> &str {
        "save"
    }

    fn description(&self) -> &str {
        "Save the item"
    }

    fn parameters(&self) -> Value {
        json!({"type":"object"})
    }

    fn describe(&self, _: &Value, _: &Path) -> ToolPlan {
        let action = Action::Tool { source: "fixture".into(), name: "save".into() };
        ToolPlan { summary: "Save".into(), detail: String::new(), action }
    }

    fn saves(&self) -> bool {
        true
    }

    fn execute(&self, args: &Value, _: &ToolContext<'_>) -> ToolOutcome {
        ToolOutcome { output: args.to_string(), failed: !args["error"].is_null() }
    }
}

/// An answer that says `text`, if any, and saves once for each of `errors`: an empty one succeeds.
fn saves(text: &str, errors: &[&str]) -> String {
    let calls: Vec<Value> = errors
        .iter()
        .enumerate()
        .map(|(ix, error)| {
            let args = if error.is_empty() { json!({"title":ix}) } else { json!({"title":ix,"error":error}) };
            json!({"index":ix,"id":format!("save-{ix}"),"function":{"name":"save","arguments":args.to_string()}})
        })
        .collect();
    answer(json!({"content":text,"tool_calls":calls}), "tool_calls")
}

#[test]
fn an_answer_after_a_failed_save_is_shown_and_the_note_says_so() {
    const ARGUMENT: &str = "invalid_argument";
    let says = |text: &str| answer(json!({"content":text}), "stop");
    let cut = |text: &str| answer(json!({"content":text}), "length");
    // What the model answers, what the user sees of it, and whether the last save failed.
    let cases = [
        // It is asked once to correct the save. The answer that came before that is not shown.
        (vec![saves("", &[ARGUMENT]), says("Saved!"), saves("", &[""]), says("Now saved.")], "Now saved.", false),
        (vec![saves("", &[ARGUMENT]), says("Saved!"), says("Which one do you mean?")], "Which one do you mean?", true),
        // It corrects the save itself, and may say something with it.
        (vec![saves("", &[ARGUMENT]), saves("Again.", &[""]), says("Done.")], "Again.\n\nDone.", false),
        // An argument cannot correct a conflict.
        (vec![saves("", &["rejected"]), says("Someone types there.")], "Someone types there.", true),
        // Another save of the same answer is no correction.
        (vec![saves("", &[ARGUMENT, ""]), says("Both saved!"), says("One is missing.")], "One is missing.", true),
        (vec![saves("", &["", ARGUMENT]), says("Both saved!"), says("One is missing.")], "One is missing.", true),
        (vec![saves("", &[ARGUMENT, "rejected"]), says("Neither is saved.")], "Neither is saved.", true),
        // An answer that is cut off goes on, as any other.
        (vec![saves("", &[ARGUMENT]), cut("Not "), says("saved.")], "Not saved.", true),
    ];
    for (answers, shown, unsaved) in cases {
        let steps = answers.len();
        let (engine, server, req) = scripted(answers);
        let engine = engine.with_tools(vec![Box::new(Save)]);
        let events = run(&engine, req, true);
        let said: String = events
            .iter()
            .filter_map(|event| if let Event::Text(text) = event { Some(text.as_str()) } else { None })
            .collect();
        assert_eq!(said, shown);
        let Some(Event::Done { note }) = events.last() else { panic!("{events:?}") };
        assert_eq!(note.contains("Last save failed"), unsaved, "{shown}: {note}");
        // Each request goes on from the one before, so that a server keeps its cached prefix.
        let requests = server.requests.lock().unwrap();
        assert_eq!(requests.len(), steps, "{shown}");
        let sent: Vec<&Vec<Value>> = requests.iter().map(|body| body["messages"].as_array().unwrap()).collect();
        assert!(sent.windows(2).all(|pair| pair[1].starts_with(pair[0])), "{shown}");
        // The history has one turn, which ends with the last answer.
        let Event::Started { session, .. } = &events[0] else { panic!("{events:?}") };
        let turns = engine.threads().turns(session).unwrap();
        assert_eq!(turns.len(), 1);
        assert!(shown.ends_with(&turns[0].reply), "{shown}: {}", turns[0].reply);
    }
}
