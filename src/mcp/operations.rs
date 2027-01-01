//! Protocol methods exposed through the same approval and filtering path as tools.
use super::{Error, Server, Tool, trust::Secrets};
use crate::tools::{OUTPUT_CHAR_CAP, ToolOutcome, truncate_head_tail};
use rmcp::{
    model::{PaginatedRequestParams, ReadResourceRequestParams, ServerCapabilities},
    service::ServiceError,
};
use serde_json::{Map, Value, json};

use super::client::Service;

fn operation(name: &str, description: &str, properties: Value, required: &[&str]) -> Tool {
    Tool {
        name: name.to_owned(),
        description: description.to_owned(),
        schema: json!({"type":"object","properties":properties,"required":required,"additionalProperties":false}),
    }
}

pub(super) fn add(tools: &mut Vec<Tool>, caps: &ServerCapabilities, server: &Server) {
    let mut methods = Vec::new();
    let page = json!({"cursor":{"type":"string","description":"nextCursor from the previous page"}});
    if caps.resources.is_some() {
        methods.push(operation("resources/list", "List resources available on this server.", page.clone(), &[]));
        methods.push(operation("resources/templates/list", "List URI templates for resources.", page.clone(), &[]));
        methods.push(operation(
            "resources/read",
            "Read a resource by URI on this server.",
            json!({"uri":{"type":"string"}}),
            &["uri"],
        ));
    }
    for method in methods {
        // A native tool with the same name must never intercept a protocol operation.
        if server.permits(&method.name) {
            tools.retain(|t| t.name != method.name);
            tools.push(method);
        }
    }
}

fn invalid(reason: &str) -> Error {
    Error::Format { what: "MCP arguments", reason: reason.into() }
}

fn required<'a>(args: &'a Map<String, Value>, key: &str) -> Result<&'a str, Error> {
    args.get(key)
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
        .ok_or_else(|| invalid(&format!("expected a nonempty {key} string")))
}

pub(super) fn failure(error: ServiceError, secrets: &Secrets) -> Error {
    if error.is_authorization_required() { Error::Auth } else { Error::Call(super::reason(error, secrets)) }
}

// Remove protocol metadata and encoded bytes before rendering untrusted content as text.
fn clean(value: &mut Value) {
    match value {
        Value::Array(items) => items.iter_mut().for_each(clean),
        Value::Object(fields) => {
            fields.remove("_meta");
            if let Some(blob) = fields.get_mut("blob") {
                *blob = json!("[binary content omitted]");
            }
            fields.values_mut().for_each(clean);
        }
        _ => {}
    }
}

pub(super) async fn run(
    service: &Service,
    name: &str,
    args: &Map<String, Value>,
    secrets: &Secrets,
) -> Result<Option<ToolOutcome>, Error> {
    let caps = &service.peer_info().ok_or(Error::Closed)?.capabilities;
    let page = || -> Result<_, Error> {
        args.get("cursor")
            .map(|_| Ok(PaginatedRequestParams::default().with_cursor(Some(required(args, "cursor")?.to_owned()))))
            .transpose()
    };
    let fail = |e| failure(e, secrets);
    let mut data = match name {
        "resources/list" if caps.resources.is_some() => json!(service.list_resources(page()?).await.map_err(fail)?),
        "resources/templates/list" if caps.resources.is_some() => {
            json!(service.list_resource_templates(page()?).await.map_err(fail)?)
        }
        "resources/read" if caps.resources.is_some() => {
            let params = ReadResourceRequestParams::new(required(args, "uri")?);
            json!(service.read_resource(params).await.map_err(fail)?)
        }
        _ => return Ok(None),
    };
    clean(&mut data);
    secrets.scrub(&mut data);
    Ok(Some(ToolOutcome { output: truncate_head_tail(&data.to_string(), OUTPUT_CHAR_CAP), failed: false }))
}
