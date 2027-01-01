//! Offline stdio fixture for trying the client. It can only echo a string.
//! This example implements just the requests used by the demo.

use serde_json::{Value, json};
use std::io::{self, BufRead, Write};

pub fn main() -> io::Result<()> {
    let mut out = io::stdout().lock();
    for line in io::stdin().lock().lines() {
        let request: Value = serde_json::from_str(&line?)?;
        let Some(id) = request.get("id") else { continue };
        let params = &request["params"];
        let result = match request["method"].as_str() {
            Some("server/discover") => json!({
                "resultType":"complete","supportedVersions":["2026-07-28"],"capabilities":{"tools":{}},
                "ttlMs":0,"cacheScope":"private"
            }),
            Some("tools/list") => json!({
                "resultType":"complete","tools":[{
                    "name":"echo","description":"Return the supplied text unchanged.",
                    "inputSchema":{"type":"object","properties":{"text":{"type":"string"}},"required":["text"]}
                }]
            }),
            Some("tools/call") if params["name"] == "echo" && params["arguments"]["text"].is_string() => json!({
                "resultType":"complete","content":[{"type":"text","text":params["arguments"]["text"]}]
            }),
            _ => {
                let error = json!({"code":-32601,"message":"Unsupported demo request"});
                writeln!(out, "{}", json!({"jsonrpc":"2.0","id":id,"error":error}))?;
                out.flush()?;
                continue;
            }
        };
        writeln!(out, "{}", json!({"jsonrpc":"2.0","id":id,"result":result}))?;
        out.flush()?;
    }
    Ok(())
}
