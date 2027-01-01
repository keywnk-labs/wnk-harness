use super::*;
use crate::tools::{ToolContext, ToolOutcome, ToolPlan};

fn add_vision_model(engine: &Engine) {
    let path = engine.models_store().path();
    let mut text = std::fs::read_to_string(path).unwrap();
    text.push_str("[[providers.local.models]]\nid='viewer'\nvision=true\n");
    std::fs::write(path, text).unwrap();
}

#[test]
fn invalid_images_do_not_begin_a_conversation() {
    let (engine, server, mut req) = scripted(vec![]);
    add_vision_model(&engine);
    req.images.push(crate::test_temp::path("missing.png"));
    let events = run(&engine, req.clone(), false);
    assert!(matches!(&events[..], [Event::Failed(reason)] if reason.contains("vision")));
    req.model = Some("viewer".into());
    let events = run(&engine, req, false);
    assert!(matches!(&events[..], [Event::Failed(reason)] if reason.contains("missing.png")));
    assert!(engine.threads().tree().unwrap().is_empty());
    assert!(server.requests.lock().unwrap().is_empty());
}

#[test]
fn a_thread_that_a_host_puts_in_place_keeps_the_prompt_but_no_image_payload() {
    let (engine, server, mut req) = scripted(vec![answer(json!({"content":"ok"}), "stop")]);
    let store = engine.threads();
    store
        .replace(
            "placed",
            &[
                json!({"role":"system","content":"rules"}),
                json!({"role":"user","content":[
                    {"type":"text","text":"Before"},
                    {"type":"image_url","image_url":{"url":"data:image/png;base64,iVBORw0KGgo="}},
                    {"type":"text","text":"After"}
                ]}),
                json!({"role":"assistant","content":"inspected"}),
            ],
        )
        .unwrap();
    assert!(!store.load("placed").unwrap().iter().any(|m| m.to_string().contains("base64")));
    req.resume = Some("placed".into());
    assert!(matches!(run(&engine, req, false).last(), Some(Event::Done { .. })));
    let bodies = server.requests.lock().unwrap();
    let text = bodies[0]["messages"][1]["content"].as_str().unwrap();
    assert!(text.contains("Before") && text.contains("After"));
    assert!(!bodies[0].to_string().contains("base64"));
}

fn attach_image(engine: &Engine, req: &mut Request) {
    add_vision_model(engine);
    req.model = Some("viewer".into());
    req.prompt = "Inspect attachment-ID-7".into();
    let path = crate::test_temp::path("private-original.png");
    std::fs::write(&path, b"\x89PNG\r\n\x1a\n").unwrap();
    req.images.push(path);
}

#[test]
fn the_active_turn_has_pixels_while_the_transcript_fork_and_resume_have_only_references() {
    let (engine, server, mut req) = scripted(vec![
        tool("list", json!({})),
        answer(json!({"content":"looked"}), "stop"),
        answer(json!({"content":"done"}), "stop"),
    ]);
    attach_image(&engine, &mut req);
    req.prompt_context = "Host note".into();
    let events = run(&engine, req.clone(), true);
    req.prompt_context.clear();
    let Event::Started { session, .. } = &events[0] else { panic!("{events:?}") };
    let store = engine.threads();
    let branch = store.fork(session, 1).unwrap();
    for id in [session, &branch] {
        let messages = store.load(id).unwrap();
        let saved = messages[1]["content"].as_str().unwrap();
        assert!(saved.contains("attachment-ID-7") && saved.contains("Earlier image 1") && !saved.contains("Host note"));
        assert!(!saved.contains("private-original.png"));
        assert!(!messages.iter().any(|m| m.to_string().contains("base64")));
    }
    // A resumed thread must not need the original file, even on a vision model.
    std::fs::remove_file(req.images.pop().unwrap()).unwrap();
    req.resume = Some(branch);
    req.prompt = "continue".into();
    assert!(matches!(run(&engine, req, false).last(), Some(Event::Done { .. })));
    let bodies = server.requests.lock().unwrap();
    for body in &bodies[..2] {
        assert_eq!(body["messages"][1]["content"][0]["text"], "Host note\n\nInspect attachment-ID-7");
        assert_eq!(body["messages"][1]["content"][1]["image_url"]["url"], "data:image/png;base64,iVBORw0KGgo=");
    }
    assert!(!bodies[2].to_string().contains("base64"));
}

#[test]
fn a_summary_of_earlier_turns_preserves_the_active_image() {
    let (engine, server, mut req) =
        scripted(vec![answer(json!({"content":"Earlier notes"}), "stop"), answer(json!({"content":"Looked"}), "stop")]);
    attach_image(&engine, &mut req);
    engine
        .threads()
        .replace(
            "long",
            &[
                json!({"role":"system","content":"test"}),
                json!({"role":"user","content":"First"}),
                json!({"role":"assistant","content":"old ".repeat(35000)}),
            ],
        )
        .unwrap();
    req.resume = Some("long".into());
    assert!(matches!(run(&engine, req, false).last(), Some(Event::Done { .. })));
    let bodies = server.requests.lock().unwrap();
    assert!(!bodies[0].to_string().contains("base64"));
    assert_eq!(bodies[1]["messages"][3]["content"][1]["image_url"]["url"], "data:image/png;base64,iVBORw0KGgo=");
}

struct View;

impl AgentTool for View {
    fn name(&self) -> &str {
        "view_image"
    }

    fn description(&self) -> &str {
        "View the requested region"
    }

    fn parameters(&self) -> Value {
        json!({"type":"object"})
    }

    fn describe(&self, _: &Value, _: &Path) -> ToolPlan {
        ToolPlan {
            summary: "Image crop".into(),
            detail: String::new(),
            action: Action::Tool { source: "fixture".into(), name: self.name().into() },
        }
    }

    fn requires_vision(&self) -> bool {
        true
    }

    fn stable_result(&self) -> bool {
        true
    }

    fn execute(&self, _: &Value, _: &ToolContext<'_>) -> ToolOutcome {
        panic!("the engine runs a tool with its host");
    }

    fn execute_with(
        &self,
        args: &Value,
        _: &ToolContext<'_>,
        _: &mut dyn FnMut(crate::tools::ToolEvent) -> Option<String>,
    ) -> (ToolOutcome, Option<Vec<u8>>) {
        let result = ToolOutcome { output: args["id"].to_string(), failed: args["failed"] == true };
        (result, Some(b"\x89PNG\r\n\x1a\n".to_vec()))
    }
}

#[test]
fn approved_images_follow_the_complete_tool_batch_are_shown_and_stay_out_of_history() {
    let batch = answer(
        json!({"tool_calls":[
            {"index":0,"id":"a","function":{"name":"view_image","arguments":r#"{"id":"left"}"#}},
            {"index":1,"id":"b","function":{"name":"view_image","arguments":r#"{"id":"empty","failed":true}"#}},
            {"index":2,"id":"c","function":{"name":"view_image","arguments":r#"{"id":"right"}"#}},
        ]}),
        "tool_calls",
    );
    let (engine, server, mut req) = scripted(vec![batch, answer(json!({"content":"reviewed"}), "stop")]);
    let engine = engine.with_tools(vec![Box::new(View)]);
    add_vision_model(&engine);
    req.model = Some("viewer".into());
    let events = run(&engine, req, true);
    let Event::Started { session, .. } = &events[0] else { panic!("{events:?}") };
    assert!(matches!(events.last(), Some(Event::Done { .. })), "{events:?}");
    assert!(!format!("{events:?}").contains("base64"));
    // The host is told of each that was looked at, and not of one that could not be.
    let shown: Vec<&str> = events
        .iter()
        .filter_map(|e| if let Event::ToolImage { id, .. } = e { Some(id.as_str()) } else { None })
        .collect();
    assert_eq!(shown, ["a", "c"]);
    let history = engine.threads().load(session).unwrap();
    assert!(history[6]["content"].as_str().unwrap().starts_with(threads::NOTICE));
    assert!(!history.iter().any(|row| row.to_string().contains("base64")));
    assert_eq!(engine.threads().turns(session).unwrap()[0].prompt, "go");
    let requests = server.requests.lock().unwrap();
    let messages = &requests[1]["messages"];
    assert_eq!(messages[3]["tool_call_id"], "a");
    assert_eq!(messages[4]["tool_call_id"], "b");
    assert_eq!(messages[5]["tool_call_id"], "c");
    let notice = messages[6]["content"].as_array().unwrap();
    assert!(notice[0]["text"].as_str().unwrap().contains("results 1, 3"));
    assert_eq!(notice.len(), 3);
    assert_eq!(notice[1]["image_url"]["url"], "data:image/png;base64,iVBORw0KGgo=");
    assert_eq!(notice[2], notice[1]);
}

#[test]
fn unapproved_and_text_only_calls_cannot_obtain_image_results() {
    for vision in [true, false] {
        let (engine, server, mut req) =
            scripted(vec![tool("view_image", json!({"id":"denied"})), answer(json!({"content":"stopped"}), "stop")]);
        let engine = engine.with_tools(vec![Box::new(View)]);
        if vision {
            add_vision_model(&engine);
            req.model = Some("viewer".into());
        }
        let events = run(&engine, req, false);
        assert_eq!(events.iter().any(|event| matches!(event, Event::NeedsApproval(_))), vision);
        let requests = server.requests.lock().unwrap();
        assert_eq!(requests[0].get("tools").is_some(), vision);
        assert!(!requests[1].to_string().contains("base64"));
    }
}
