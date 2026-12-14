//! The coding agent's browser: the in-app browser pane of xctx, driven through the app's control socket.
//!
//! The same actions are reachable three ways, so the agent can use whichever fits: the `browser` tool, the
//! command line (`harness browser snapshot`, for scripts and "code mode"), and an MCP server
//! (`harness browser mcp`) for other agents. All of them go through [`perform`].
//!
//! It only works inside xctx, which hands each terminal the socket's path in `XCTX_CONTROL`. The agent can drive
//! only the pages it opened itself.

use anyhow::{Context, Result, anyhow, bail};
use serde_json::{Value, json};
use std::{
    io::{BufRead, BufReader, Write},
    os::unix::net::UnixStream,
    time::Duration,
};

/// How long a call may take before it is given up on. The app limits each call too; this is the backstop.
const CALL_TIMEOUT: Duration = Duration::from_secs(120);

/// A screenshot to show the model.
pub struct Image {
    pub mime: &'static str,
    pub base64: String,
}

/// What an action answers: text for the model, and any screenshots.
#[derive(Default)]
pub struct Reply {
    pub text: String,
    pub images: Vec<Image>,
}

/// A connection to the app's control socket.
pub struct Client {
    reader: BufReader<UnixStream>,
    writer: UnixStream,
    next: u64,
}

impl Client {
    pub fn connect() -> Result<Self> {
        let path = std::env::var("XCTX_CONTROL").map_err(|_| {
            anyhow!("the browser is only available inside the xctx app (XCTX_CONTROL is not set)")
        })?;
        let stream = UnixStream::connect(&path).with_context(|| {
            format!("could not reach xctx at {path}; was the app restarted? open a new terminal")
        })?;
        stream.set_read_timeout(Some(CALL_TIMEOUT))?;
        Ok(Self {
            writer: stream.try_clone()?,
            reader: BufReader::new(stream),
            next: 0,
        })
    }

    pub fn call(&mut self, method: &str, params: Value) -> Result<Value> {
        self.next += 1;
        let id = self.next;
        writeln!(
            self.writer,
            "{}",
            json!({ "id": id, "method": method, "params": params })
        )?;
        let mut line = String::new();
        if self.reader.read_line(&mut line)? == 0 {
            bail!("xctx closed the connection");
        }
        let mut reply: Value =
            serde_json::from_str(&line).context("xctx sent something unreadable")?;
        match reply["error"].as_str() {
            Some(error) => bail!("{error}"),
            None => Ok(reply["result"].take()),
        }
    }
}

/// The actions, for the tool's description and the CLI's help.
pub const ACTIONS: &str = "open [url] (shows a page: reuses your page, or opens one beside the terminal; with no url, the start page), \
new_page [url] (a second page), pages, select <page>, close, navigate <url>|back|forward|reload, \
snapshot (the page as text, each interactive element tagged with a uid), screenshot, \
click <uid> | click <x,y>, double_click, hover, fill <uid> <text>, type <text>, press <key> (Enter, Tab, Meta+a…), \
scroll <up|down|top|bottom|uid>, wait <text>, eval <javascript>, console, network";

fn string<'a>(args: &'a Value, key: &str) -> Option<&'a str> {
    args[key].as_str().filter(|s| !s.is_empty())
}

fn need<'a>(args: &'a Value, key: &str, action: &str) -> Result<&'a str> {
    string(args, key).with_context(|| format!("`{action}` needs `{key}`"))
}

/// Which page a call means, if the caller named one.
fn page(args: &Value) -> Value {
    match args["page"].as_u64() {
        Some(n) => json!({ "page": n }),
        None => json!({}),
    }
}

fn with_page(args: &Value, mut params: Value) -> Value {
    if let (Some(p), Some(extra)) = (params.as_object_mut(), page(args).as_object()) {
        p.extend(extra.clone());
    }
    params
}

/// A point given as `x` and `y`, either way.
fn point(args: &Value) -> Option<(f64, f64)> {
    Some((args["x"].as_f64()?, args["y"].as_f64()?))
}

/// The element or point an action targets.
fn target(args: &Value, action: &str) -> Result<Value> {
    match (string(args, "uid"), point(args)) {
        (Some(uid), _) => Ok(json!({ "uid": uid })),
        (None, Some((x, y))) => Ok(json!({ "x": x, "y": y })),
        _ => bail!("`{action}` needs a `uid` from a snapshot, or `x` and `y`"),
    }
}

/// Runs one action against the app and describes the outcome for the model.
pub fn perform(client: &mut Client, action: &str, args: &Value) -> Result<Reply> {
    let text = |t: String| Reply {
        text: t,
        images: Vec::new(),
    };
    match action {
        "pages" => {
            let result = client.call("pages", json!({}))?;
            let pages = result["pages"].as_array().cloned().unwrap_or_default();
            if pages.is_empty() {
                return Ok(text("no pages open; use open <url>".into()));
            }
            Ok(text(
                pages.iter().map(page_line).collect::<Vec<_>>().join("\n"),
            ))
        }
        "open" => {
            let pages = client.call("pages", json!({}))?;
            let has_page = pages["pages"].as_array().is_some_and(|p| !p.is_empty());
            let reply = match (string(args, "url"), has_page) {
                (Some(url), true) => {
                    client.call("navigate", with_page(args, json!({ "url": url })))?
                }
                (Some(url), false) => client.call("new_page", json!({ "url": url }))?,
                // "Open the browser": bring the page you have to the front, or open the start page.
                (None, true) => client.call("select_page", page(args))?,
                (None, false) => client.call("new_page", json!({}))?,
            };
            Ok(text(page_line(&reply)))
        }
        "new_page" | "new" => Ok(text(page_line(&client.call(
            "new_page",
            json!({ "url": args["url"], "focus": args["focus"] }),
        )?))),
        "navigate" | "goto" => {
            let params = match string(args, "url") {
                Some(url) => json!({ "url": url }),
                None => json!({ "action": need(args, "type", action)? }),
            };
            Ok(text(page_line(
                &client.call("navigate", with_page(args, params))?,
            )))
        }
        "back" | "forward" | "reload" => Ok(text(page_line(
            &client.call("navigate", with_page(args, json!({ "action": action })))?,
        ))),
        "select" => Ok(text(page_line(&client.call("select_page", page(args))?))),
        "close" => {
            let closed = client.call("close_page", page(args))?;
            Ok(text(format!("closed page {}", closed["closed"])))
        }
        "snapshot" => {
            let r = client.call("snapshot", page(args))?;
            let v = &r["viewport"];
            Ok(text(format!(
                "page {} · {} · {}\nviewport {}x{}, scrolled {}/{}px\n\n{}",
                r["page"],
                r["title"].as_str().unwrap_or(""),
                r["url"].as_str().unwrap_or(""),
                v["width"],
                v["height"],
                v["scrollY"],
                v["pageHeight"],
                r["outline"].as_str().unwrap_or("(empty page)"),
            )))
        }
        "screenshot" => {
            let r = client.call("screenshot", page(args))?;
            let data = r["png_base64"]
                .as_str()
                .context("the app sent no image")?
                .to_owned();
            Ok(Reply {
                text: format!(
                    "screenshot of page {} ({}x{} px; one pixel is one CSS pixel, so a point in the image is the `x`,`y` to click) · {}",
                    r["page"],
                    r["pixels"][0],
                    r["pixels"][1],
                    r["url"].as_str().unwrap_or("")
                ),
                images: vec![Image {
                    mime: "image/png",
                    base64: data,
                }],
            })
        }
        "click" | "double_click" => {
            let mut params = target(args, action)?;
            params["double"] = json!(action == "double_click" || args["double"] == true);
            let r = client.call("click", with_page(args, params))?;
            if r["navigated"] == true {
                return Ok(text(format!(
                    "clicked; the page navigated\n{}",
                    page_line(&r)
                )));
            }
            let c = &r["clicked"];
            let mut out = format!(
                "clicked {} \"{}\"",
                c["role"].as_str().unwrap_or(""),
                c["name"].as_str().unwrap_or("")
            );
            if !r["obstructedBy"].is_null() {
                out.push_str(&format!(
                    " (something else was on top: {} \"{}\")",
                    r["obstructedBy"]["role"].as_str().unwrap_or(""),
                    r["obstructedBy"]["name"].as_str().unwrap_or("")
                ));
            }
            Ok(text(format!("{out}\n{}", page_line(&r))))
        }
        "hover" => {
            let r = client.call("hover", with_page(args, target(args, action)?))?;
            Ok(text(format!(
                "hovering {} \"{}\"",
                r["hovered"]["role"].as_str().unwrap_or(""),
                r["hovered"]["name"].as_str().unwrap_or("")
            )))
        }
        "fill" => {
            let value = args["text"]
                .as_str()
                .or_else(|| args["value"].as_str())
                .context("`fill` needs `text`")?;
            let uid = need(args, "uid", action)?;
            let r = client.call(
                "fill",
                with_page(args, json!({ "uid": uid, "value": value })),
            )?;
            Ok(text(format!(
                "filled \"{}\" with \"{}\"",
                r["filled"]["name"].as_str().unwrap_or(""),
                r["value"].as_str().unwrap_or("")
            )))
        }
        "type" => {
            let input = need(args, "text", action)?;
            let r = client.call(
                "type",
                with_page(args, json!({ "text": input, "uid": args["uid"] })),
            )?;
            Ok(text(format!(
                "typed into {} \"{}\"",
                r["typedInto"]["role"].as_str().unwrap_or(""),
                r["typedInto"]["name"].as_str().unwrap_or("")
            )))
        }
        "press" => {
            let key = need(args, "key", action)?;
            let r = client.call(
                "press",
                with_page(args, json!({ "key": key, "uid": args["uid"] })),
            )?;
            if r["navigated"] == true {
                return Ok(text(format!(
                    "pressed {key}; the page navigated\n{}",
                    page_line(&r)
                )));
            }
            Ok(text(format!("pressed {key}\n{}", page_line(&r))))
        }
        "scroll" => {
            let mut params = json!({});
            match string(args, "direction") {
                Some("up") => params["dy"] = json!(-600),
                Some("down") => params["dy"] = json!(600),
                Some(edge @ ("top" | "bottom")) => params["to"] = json!(edge),
                _ if string(args, "uid").is_some() => params["uid"] = args["uid"].clone(),
                _ => bail!("`scroll` needs `direction` (up, down, top, bottom) or a `uid`"),
            }
            let r = client.call("scroll", with_page(args, params))?;
            Ok(text(format!(
                "scrolled to {}/{}px",
                r["scrollY"], r["pageHeight"]
            )))
        }
        "wait" => {
            let params = match (string(args, "text"), string(args, "selector")) {
                (Some(t), _) => json!({ "text": t, "timeout": args["timeout"] }),
                (None, Some(s)) => json!({ "selector": s, "timeout": args["timeout"] }),
                _ => bail!("`wait` needs `text` or `selector`"),
            };
            client.call("wait", with_page(args, params))?;
            Ok(text("found it".into()))
        }
        "eval" | "evaluate" => {
            let script = string(args, "script")
                .or_else(|| string(args, "text"))
                .context("`eval` needs `script`")?;
            let r = client.call("evaluate", with_page(args, json!({ "script": script })))?;
            let shown = serde_json::to_string_pretty(&r["result"])?;
            Ok(text(clip(&shown, 20_000)))
        }
        "console" => {
            let r = client.call(
                "console",
                with_page(args, json!({ "clear": args["clear"] })),
            )?;
            let lines: Vec<String> = r
                .as_array()
                .into_iter()
                .flatten()
                .map(|e| {
                    format!(
                        "[{}] {}",
                        e["level"].as_str().unwrap_or("log"),
                        e["text"].as_str().unwrap_or("")
                    )
                })
                .collect();
            Ok(text(if lines.is_empty() {
                "(nothing logged)".into()
            } else {
                clip(&lines.join("\n"), 20_000)
            }))
        }
        "network" => {
            let r = client.call(
                "network",
                with_page(args, json!({ "clear": args["clear"] })),
            )?;
            let mut lines: Vec<String> = r
                .as_array()
                .into_iter()
                .flatten()
                .map(|e| {
                    let status = e["status"].as_u64().map_or_else(
                        || {
                            e["error"]
                                .as_str()
                                .map_or("—".into(), |er| format!("failed: {er}"))
                        },
                        |s| s.to_string(),
                    );
                    format!(
                        "{} {} {} {}ms {}",
                        e["type"].as_str().unwrap_or(""),
                        e["method"].as_str().unwrap_or("GET"),
                        status,
                        e["ms"],
                        e["url"].as_str().unwrap_or("")
                    )
                })
                .collect();
            let more = lines.len().saturating_sub(100);
            lines.truncate(100);
            if more > 0 {
                lines.push(format!("… and {more} more"));
            }
            Ok(text(if lines.is_empty() {
                "(no requests)".into()
            } else {
                lines.join("\n")
            }))
        }
        other => bail!("unknown browser action `{other}`; the actions are: {ACTIONS}"),
    }
}

fn clip(text: &str, max: usize) -> String {
    if text.len() <= max {
        return text.to_owned();
    }
    let mut end = max;
    while !text.is_char_boundary(end) {
        end -= 1;
    }
    format!("{}\n… (cut at {max} bytes)", &text[..end])
}

fn page_line(v: &Value) -> String {
    format!(
        "page {}: {} — {}{}",
        v["page"],
        v["title"]
            .as_str()
            .filter(|t| !t.is_empty())
            .unwrap_or("(no title)"),
        v["url"].as_str().unwrap_or(""),
        if v["loading"] == true {
            " (still loading)"
        } else {
            ""
        }
    )
}

/// The agent's `browser` tool: connect, perform, and queue any screenshot for the model to see.
pub fn tool(input: &Value) -> Result<String> {
    let action = input["action"]
        .as_str()
        .context("missing string argument `action`")?;
    let mut client = Client::connect()?;
    let reply = perform(&mut client, action, input)?;
    crate::tools::queue_images(reply.images);
    Ok(reply.text)
}

// ---------------------------------------------------------------------------------------------------------
// Command line: `harness browser <action> [args]`, for scripts and code mode.

/// `harness browser …`: one action, its result on stdout. Returns the exit code.
pub fn cli(args: &[String]) -> i32 {
    match cli_run(args) {
        Ok(()) => 0,
        Err(error) => {
            eprintln!("{error:#}");
            1
        }
    }
}

fn cli_run(args: &[String]) -> Result<()> {
    let (flags, words) = split_flags(args);
    let Some(action) = words.first().map(String::as_str) else {
        bail!(
            "usage: harness browser <action> [args]\nactions: {ACTIONS}\nalso: --page N to pick a page, `mcp` to run as an MCP server"
        );
    };
    if action == "mcp" {
        return mcp();
    }
    let mut input = parse_words(action, &words[1..])?;
    if let Some(page) = flags.page {
        input["page"] = json!(page);
    }
    input["action"] = json!(action);
    if action == "screenshot" {
        let mut client = Client::connect()?;
        let reply = perform(&mut client, action, &input)?;
        let image = reply.images.first().context("no image")?;
        let path = string(&input, "path")
            .map(str::to_owned)
            .unwrap_or_else(|| format!("/tmp/xctx-shot-{}.png", std::process::id()));
        std::fs::write(&path, base64_decode(&image.base64)?)?;
        println!("{path}\n{}", reply.text);
        return Ok(());
    }
    let mut client = Client::connect()?;
    println!("{}", perform(&mut client, action, &input)?.text);
    Ok(())
}

struct Flags {
    page: Option<u64>,
}

/// `--page N` (or `--page=N`) wherever it appears; everything else stays in order.
fn split_flags(args: &[String]) -> (Flags, Vec<String>) {
    let mut flags = Flags { page: None };
    let mut words = Vec::new();
    let mut iter = args.iter();
    while let Some(arg) = iter.next() {
        if let Some(n) = arg.strip_prefix("--page=") {
            flags.page = n.parse().ok();
        } else if arg == "--page" {
            flags.page = iter.next().and_then(|n| n.parse().ok());
        } else {
            words.push(arg.clone());
        }
    }
    (flags, words)
}

/// The words after an action as the arguments the action takes.
fn parse_words(action: &str, words: &[String]) -> Result<Value> {
    let rest = words.join(" ");
    let number = |s: &String| s.trim_end_matches(',').parse::<f64>().ok();
    Ok(match action {
        "open" | "new_page" | "new" | "navigate" | "goto" if !rest.is_empty() => {
            json!({ "url": rest })
        }
        "select" | "close" => words
            .first()
            .and_then(|w| w.parse::<u64>().ok())
            .map_or(json!({}), |n| json!({ "page": n })),
        "click" | "double_click" | "hover" => match words {
            [x, y] if number(x).is_some() && number(y).is_some() => {
                json!({ "x": number(x), "y": number(y) })
            }
            [x] if x.contains(',') => {
                let (a, b) = x.split_once(',').unwrap_or_default();
                json!({ "x": a.parse::<f64>().ok(), "y": b.parse::<f64>().ok() })
            }
            [uid, ..] => json!({ "uid": uid }),
            [] => json!({}),
        },
        "fill" => match words {
            [uid, text @ ..] => json!({ "uid": uid, "text": text.join(" ") }),
            [] => json!({}),
        },
        "type" => json!({ "text": rest }),
        "press" => json!({ "key": rest }),
        "scroll" => match words.first().map(String::as_str) {
            Some(d @ ("up" | "down" | "top" | "bottom")) => json!({ "direction": d }),
            Some(uid) => json!({ "uid": uid }),
            None => json!({}),
        },
        "wait" => json!({ "text": rest }),
        "eval" | "evaluate" => json!({ "script": rest }),
        "console" | "network" => json!({ "clear": words.iter().any(|w| w == "--clear") }),
        "screenshot" => words.first().map_or(json!({}), |p| json!({ "path": p })),
        _ => json!({}),
    })
}

fn base64_decode(text: &str) -> Result<Vec<u8>> {
    use base64::{Engine as _, engine::general_purpose::STANDARD};
    Ok(STANDARD.decode(text)?)
}

// ---------------------------------------------------------------------------------------------------------
// MCP server: `harness browser mcp`, newline-delimited JSON-RPC on stdio. The tool names and arguments follow
// the Chrome DevTools MCP server where the page model allows, so agents already using it work unchanged.

/// `(name, description, input schema, action, how its arguments map to the action's)`.
type McpTool = (
    &'static str,
    &'static str,
    Value,
    &'static str,
    fn(&Value) -> Value,
);

fn mcp_tools() -> Vec<McpTool> {
    let uid =
        json!({ "type": "string", "description": "the uid of an element from take_snapshot" });
    let page =
        json!({ "type": "integer", "description": "the page to act on; default is the newest" });
    let obj = |props: Value, required: &[&str]| json!({ "type": "object", "properties": props, "required": required });
    vec![
        (
            "list_pages",
            "List the pages you have open in the xctx browser.",
            obj(json!({}), &[]),
            "pages",
            |_| json!({}),
        ),
        (
            "new_page",
            "Open a page beside the terminal in the xctx browser.",
            obj(json!({ "url": { "type": "string" } }), &["url"]),
            "new_page",
            |a| json!({ "url": a["url"] }),
        ),
        (
            "select_page",
            "Bring a page to the front.",
            obj(json!({ "pageId": page.clone() }), &["pageId"]),
            "select",
            |a| json!({ "page": a["pageId"] }),
        ),
        (
            "close_page",
            "Close a page.",
            obj(json!({ "pageId": page.clone() }), &["pageId"]),
            "close",
            |a| json!({ "page": a["pageId"] }),
        ),
        (
            "navigate_page",
            "Go to a url, or back, forward or reload.",
            obj(
                json!({ "type": { "type": "string", "enum": ["url", "back", "forward", "reload"] }, "url": { "type": "string" } }),
                &[],
            ),
            "navigate",
            |a| match a["type"].as_str() {
                Some(t @ ("back" | "forward" | "reload")) => json!({ "type": t }),
                _ => json!({ "url": a["url"] }),
            },
        ),
        (
            "take_snapshot",
            "The page as text with a uid on every interactive element. Prefer this to screenshots.",
            obj(json!({}), &[]),
            "snapshot",
            |_| json!({}),
        ),
        (
            "take_screenshot",
            "A screenshot of the page; one image pixel is one CSS pixel.",
            obj(json!({}), &[]),
            "screenshot",
            |_| json!({}),
        ),
        (
            "click",
            "Click an element.",
            obj(
                json!({ "uid": uid.clone(), "dblClick": { "type": "boolean" } }),
                &["uid"],
            ),
            "click",
            |a| json!({ "uid": a["uid"], "double": a["dblClick"] }),
        ),
        (
            "click_at",
            "Click at a point of the screenshot (computer use).",
            obj(
                json!({ "x": { "type": "number" }, "y": { "type": "number" }, "dblClick": { "type": "boolean" } }),
                &["x", "y"],
            ),
            "click",
            |a| json!({ "x": a["x"], "y": a["y"], "double": a["dblClick"] }),
        ),
        (
            "hover",
            "Hover an element.",
            obj(json!({ "uid": uid.clone() }), &["uid"]),
            "hover",
            |a| json!({ "uid": a["uid"] }),
        ),
        (
            "fill",
            "Type a value into an input, textarea or select.",
            obj(
                json!({ "uid": uid.clone(), "value": { "type": "string" } }),
                &["uid", "value"],
            ),
            "fill",
            |a| json!({ "uid": a["uid"], "text": a["value"] }),
        ),
        (
            "type_text",
            "Type text into the focused element.",
            obj(json!({ "text": { "type": "string" } }), &["text"]),
            "type",
            |a| json!({ "text": a["text"] }),
        ),
        (
            "press_key",
            "Press a key or combination such as Enter or Meta+a.",
            obj(json!({ "key": { "type": "string" } }), &["key"]),
            "press",
            |a| json!({ "key": a["key"] }),
        ),
        (
            "scroll",
            "Scroll up, down, to the top or bottom, or to an element.",
            obj(
                json!({ "direction": { "type": "string", "enum": ["up", "down", "top", "bottom"] }, "uid": uid.clone() }),
                &[],
            ),
            "scroll",
            |a| json!({ "direction": a["direction"], "uid": a["uid"] }),
        ),
        (
            "evaluate_script",
            "Run JavaScript in the page and return its JSON result. Takes a function such as `() => document.title` or an expression.",
            obj(json!({ "function": { "type": "string" } }), &["function"]),
            "eval",
            |a| {
                let f = a["function"].as_str().unwrap_or_default().trim();
                let is_function = f.starts_with("(") && f.contains("=>")
                    || f.starts_with("function")
                    || f.starts_with("async");
                json!({ "script": if is_function { format!("({f})()") } else { f.to_owned() } })
            },
        ),
        (
            "wait_for",
            "Wait until some text appears on the page.",
            obj(
                json!({ "text": { "type": "string" }, "timeout": { "type": "integer" } }),
                &["text"],
            ),
            "wait",
            |a| json!({ "text": a["text"], "timeout": a["timeout"] }),
        ),
        (
            "list_console_messages",
            "What the page has logged to its console.",
            obj(json!({}), &[]),
            "console",
            |_| json!({}),
        ),
        (
            "list_network_requests",
            "The requests the page has made.",
            obj(json!({}), &[]),
            "network",
            |_| json!({}),
        ),
    ]
}

fn mcp() -> Result<()> {
    let tools = mcp_tools();
    let mut client: Option<Client> = None;
    let stdin = std::io::stdin();
    let mut out = std::io::stdout().lock();
    for line in stdin.lock().lines() {
        let line = line?;
        let Ok(request) = serde_json::from_str::<Value>(&line) else {
            continue;
        };
        let id = request["id"].clone();
        let reply = match request["method"].as_str().unwrap_or("") {
            "initialize" => Some(json!({
                "protocolVersion": request["params"]["protocolVersion"].as_str().unwrap_or("2024-11-05"),
                "capabilities": { "tools": {} },
                "serverInfo": { "name": "xctx-browser", "version": env!("CARGO_PKG_VERSION") },
            })),
            "ping" => Some(json!({})),
            "tools/list" => Some(
                json!({ "tools": tools.iter().map(|(name, description, schema, ..)| json!({ "name": name, "description": description, "inputSchema": schema })).collect::<Vec<_>>() }),
            ),
            "tools/call" => {
                let name = request["params"]["name"].as_str().unwrap_or("");
                let arguments = &request["params"]["arguments"];
                let outcome = match tools.iter().find(|t| t.0 == name) {
                    None => Err(anyhow!("unknown tool {name}")),
                    Some((_, _, _, action, map)) => (|| {
                        if client.is_none() {
                            client = Some(Client::connect()?);
                        }
                        let mut args = map(arguments);
                        if let Some(p) = arguments["pageId"]
                            .as_u64()
                            .or_else(|| arguments["page"].as_u64())
                        {
                            args["page"] = json!(p);
                        }
                        let result =
                            perform(client.as_mut().expect("connected above"), action, &args);
                        if result.is_err() {
                            client = None; // reconnect next time, in case the app restarted
                        }
                        result
                    })(),
                };
                Some(match outcome {
                    Ok(reply) => {
                        let mut content = vec![json!({ "type": "text", "text": reply.text })];
                        content.extend(reply.images.iter().map(
                            |i| json!({ "type": "image", "data": i.base64, "mimeType": i.mime }),
                        ));
                        json!({ "content": content })
                    }
                    Err(error) => {
                        json!({ "content": [{ "type": "text", "text": format!("{error:#}") }], "isError": true })
                    }
                })
            }
            // Notifications (initialized, cancelled…) and anything unknown get no reply.
            _ => None,
        };
        if let (Some(result), false) = (reply, id.is_null()) {
            writeln!(
                out,
                "{}",
                json!({ "jsonrpc": "2.0", "id": id, "result": result })
            )?;
            out.flush()?;
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn words(s: &str) -> Vec<String> {
        s.split_whitespace().map(str::to_owned).collect()
    }

    #[test]
    fn command_line_words_become_action_arguments() {
        assert_eq!(
            parse_words("open", &words("https://a.dev/x")).unwrap(),
            json!({ "url": "https://a.dev/x" })
        );
        assert_eq!(
            parse_words("click", &words("e12")).unwrap(),
            json!({ "uid": "e12" })
        );
        assert_eq!(
            parse_words("click", &words("120 340")).unwrap(),
            json!({ "x": 120.0, "y": 340.0 })
        );
        assert_eq!(
            parse_words("click", &words("120,340")).unwrap(),
            json!({ "x": 120.0, "y": 340.0 })
        );
        assert_eq!(
            parse_words("fill", &words("e3 hello big world")).unwrap(),
            json!({ "uid": "e3", "text": "hello big world" })
        );
        assert_eq!(
            parse_words("scroll", &words("down")).unwrap(),
            json!({ "direction": "down" })
        );
        assert_eq!(
            parse_words("eval", &words("document.title + 1")).unwrap(),
            json!({ "script": "document.title + 1" })
        );
        assert_eq!(
            parse_words("console", &words("--clear")).unwrap(),
            json!({ "clear": true })
        );
    }

    #[test]
    fn the_page_flag_can_go_anywhere() {
        let (flags, rest) = split_flags(&words("snapshot --page 4"));
        assert_eq!((flags.page, rest), (Some(4), words("snapshot")));
        let (flags, rest) = split_flags(&words("--page=2 click e1"));
        assert_eq!((flags.page, rest), (Some(2), words("click e1")));
    }

    #[test]
    fn missing_arguments_say_which() {
        let error = target(&json!({}), "click").unwrap_err().to_string();
        assert!(error.contains("uid") && error.contains("x"), "{error}");
        assert_eq!(
            target(&json!({ "x": 1, "y": 2 }), "click").unwrap(),
            json!({ "x": 1.0, "y": 2.0 })
        );
        assert!(
            need(&json!({}), "url", "open")
                .unwrap_err()
                .to_string()
                .contains("`open` needs `url`")
        );
    }

    #[test]
    fn every_mcp_tool_maps_onto_a_known_action() {
        for (name, _, schema, action, map) in mcp_tools() {
            assert_eq!(schema["type"], "object", "{name}");
            // Each mapping must produce an object the action can read.
            assert!(map(&json!({})).is_object(), "{name}");
            assert!(
                ACTIONS.contains(action) || ["pages", "select", "close"].contains(&action),
                "{name} -> {action}"
            );
        }
    }

    #[test]
    fn evaluate_script_wraps_functions_and_leaves_expressions() {
        let tools = mcp_tools();
        let (_, _, _, _, map) = tools.iter().find(|t| t.0 == "evaluate_script").unwrap();
        assert_eq!(
            map(&json!({ "function": "() => document.title" })),
            json!({ "script": "(() => document.title)()" })
        );
        assert_eq!(
            map(&json!({ "function": "document.title" })),
            json!({ "script": "document.title" })
        );
    }
}
