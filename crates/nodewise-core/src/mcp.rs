//! nodewise's reads as tools of the Model Context Protocol (`nodewise mcp`): an agent's client starts it
//! and lists `nodewise_context`, `nodewise_map`, `nodewise_find`, `nodewise_show` and `nodewise_callers` beside its own
//! tools. Each runs this program's command of the same name in the project and gives back what
//! it printed.

use std::io::{BufRead, Write};

use anyhow::Result;
use serde_json::{Value, json};

/// The tools: name, what it does, its argument (name, what it is), and the command it runs.
const TOOLS: &[(&str, &str, &str, &str, &str)] = &[
    (
        "nodewise_context",
        "What a change needs to read, in one call: compact by default (short named nodes whole, long/text-matched as signature + matching lines, plus docs). Use before reading files.",
        "terms",
        "node names or ids, and quoted texts the code holds, e.g. [\"ui_example\", \"Outcome::Then\"]",
        "context",
    ),
    (
        "nodewise_map",
        "The project at a glance: each module with its file and its nodes' names, the most called first.",
        "",
        "",
        "map",
    ),
    (
        "nodewise_find",
        "Find nodes, struct fields/variants, modules, code lines, and doc lines matching a name or text.",
        "query",
        "a name, text, or question",
        "find",
    ),
    (
        "nodewise_search",
        "Semantic search: find nodes by what they do (e.g. 'where is the build folder chosen').",
        "query",
        "natural-language description of what the node does",
        "search",
    ),
    (
        "nodewise_show",
        "Show a node, field/variant (Type.field), module, or doc file (signature, doc, callers, callees, code).",
        "node",
        "a node id/name, Type.field, module, or doc path",
        "show",
    ),
    (
        "nodewise_callers",
        "Who calls or uses a node or Type.field, with call-site lines.",
        "node",
        "a node id/name or Type.field",
        "callers",
    ),
];

/// Serves the tools on stdin and stdout (a JSON-RPC message a line) until stdin closes.
pub fn serve() -> Result<()> {
    let stdin = std::io::stdin();
    let mut out = std::io::stdout();
    for line in stdin.lock().lines() {
        let line = line?;
        if line.trim().is_empty() {
            continue;
        }
        let Ok(msg) = serde_json::from_str::<Value>(&line) else { continue };
        let Some(id) = msg.get("id").cloned() else { continue };
        let method = msg["method"].as_str().unwrap_or("");
        let result = match method {
            "initialize" => json!({
                "protocolVersion": msg["params"]["protocolVersion"].as_str().unwrap_or("2025-06-18"),
                "capabilities": {"tools": {}},
                "serverInfo": {"name": "nodewise", "version": env!("CARGO_PKG_VERSION")}
            }),
            "tools/list" => json!({"tools": tool_list()}),
            "tools/call" => call(&msg["params"]),
            "ping" => json!({}),
            _ => {
                writeln!(
                    out,
                    "{}",
                    json!({"jsonrpc": "2.0", "id": id, "error": {"code": -32601, "message": format!("no method {method}")}})
                )?;
                out.flush()?;
                continue;
            }
        };
        writeln!(out, "{}", json!({"jsonrpc": "2.0", "id": id, "result": result}))?;
        out.flush()?;
    }
    Ok(())
}

fn tool_list() -> Vec<Value> {
    TOOLS
        .iter()
        .map(|(name, what, arg, arg_what, _)| {
            let schema = match (*arg, *name) {
                ("", _) => json!({"type": "object", "properties": {}}),
                (a, "nodewise_context") => json!({"type": "object", "properties": {a: {"type": "array", "items": {"type": "string"}, "description": arg_what}}, "required": [a]}),
                (a, _) => json!({"type": "object", "properties": {a: {"type": "string", "description": arg_what}}, "required": [a]}),
            };
            json!({"name": name, "description": what, "inputSchema": schema})
        })
        .collect()
}

fn call(params: &Value) -> Value {
    let name = params["name"].as_str().unwrap_or("");
    let Some((_, _, arg, _, command)) = TOOLS.iter().find(|t| t.0 == name) else {
        return json!({"content": [{"type": "text", "text": format!("no tool {name}")}], "isError": true});
    };
    let mut args: Vec<String> = vec![command.to_string()];
    match &params["arguments"][*arg] {
        Value::Array(a) => args.extend(a.iter().filter_map(|v| v.as_str().map(str::to_string))),
        Value::String(s) => args.push(s.clone()),
        _ => {}
    }
    if *command == "show" {
        args.push("--body".into());
    } else if *command == "callers" {
        args.push("--lines".into());
    }
    let run = std::env::current_exe().and_then(|exe| std::process::Command::new(exe).args(&args).output());
    match run {
        Ok(o) => {
            let mut text = String::from_utf8_lossy(&o.stdout).to_string();
            let err = String::from_utf8_lossy(&o.stderr);
            if !err.trim().is_empty() {
                text.push_str(&err);
            }
            json!({"content": [{"type": "text", "text": text}], "isError": !o.status.success()})
        }
        Err(e) => {
            json!({"content": [{"type": "text", "text": format!("nodewise could not run: {e}")}], "isError": true})
        }
    }
}
