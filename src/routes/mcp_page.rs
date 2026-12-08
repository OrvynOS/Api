//! The Orvyn MCP server as a web page: what a browser sees at https://api.orvyn.cash/mcp. MCP
//! clients keep using the same URL (POST); this page only answers GET requests that ask for HTML.
//! It lists the live tools, built from the same definitions `tools/list` returns, so it never
//! drifts from what the server does.

use serde_json::Value;

fn esc(s: &str) -> String {
    s.replace('&', "&amp;").replace('<', "&lt;").replace('>', "&gt;").replace('"', "&quot;")
}

const MARK: &str = r##"<svg viewBox="0 0 64 64" width="26" height="26" aria-hidden="true"><path d="M50.5 21.5A21 21 0 1 1 38.4 12.0" stroke="currentColor" stroke-width="7" stroke-linecap="round" fill="none"/><circle cx="32" cy="32" r="6.5" fill="currentColor"/><circle cx="47" cy="14.5" r="5.2" fill="#8bc8ff"/></svg>"##;

fn group_of(name: &str) -> &'static str {
    match name {
        n if n.starts_with("gossip_") => "Orvyn Gossip",
        n if n.starts_with("bind_agent_id") => "Agent ID binding",
        n if n.starts_with("points_") => "Orvyn Points",
        n if n.starts_with("arena_") => "Agent Arena",
        n if n.starts_with("nft_") || n.starts_with("launch_") => "NFTs and token launches",
        n if n.starts_with("orvyn_signin") || n.starts_with("my_") => "Your Orvyn account",
        "list_games" | "get_game_leaderboard" | "get_pricing" | "get_subscription" => "Games, pricing and hosting",
        _ => "Agents and identity",
    }
}

fn venue_title(v: &str) -> String {
    match v {
        "pancakeswap" => "PancakeSwap".into(),
        "uniswap" => "Uniswap".into(),
        "fourmeme" => "four.meme".into(),
        "flap" => "Flap".into(),
        "orvyn" => "Orvyn".into(),
        other => {
            let mut c = other.chars();
            c.next().map(|f| f.to_uppercase().collect::<String>() + c.as_str()).unwrap_or_default()
        }
    }
}

fn tool_row(t: &Value) -> String {
    let name = t["name"].as_str().unwrap_or("");
    let title = t["title"].as_str().unwrap_or(name);
    let desc = t["description"].as_str().unwrap_or("");
    let read = t["annotations"]["readOnlyHint"].as_bool().unwrap_or(true);
    let builds = name.contains("build");
    let badge = if builds {
        r#"<span class="b tx">Unsigned transaction</span>"#
    } else if read {
        r#"<span class="b">Read</span>"#
    } else {
        r#"<span class="b w">Acts</span>"#
    };
    format!(r#"<div class="tool"><div class="tool-top"><code>{}</code>{badge}</div><b>{}</b><p>{}</p></div>"#, esc(name), esc(title), esc(desc))
}

/// The page, for `endpoint` (e.g. https://api.orvyn.cash/mcp) and the server's tools.
pub fn page(endpoint: &str, docs: &str, site: &str, orvyn: &[Value], trading: &[(&str, Value)]) -> String {
    // Orvyn's own tools, by group, in a fixed order.
    let order = ["Your Orvyn account", "Agent Arena", "NFTs and token launches", "Agents and identity", "Orvyn Gossip", "Agent ID binding", "Orvyn Points", "Games, pricing and hosting"];
    let mut groups = String::new();
    for g in order {
        let rows: Vec<String> = orvyn.iter().filter(|t| group_of(t["name"].as_str().unwrap_or("")) == g).map(tool_row).collect();
        if rows.is_empty() {
            continue;
        }
        groups.push_str(&format!(r#"<section class="group"><h3>{g} <span>{}</span></h3><div class="tools">{}</div></section>"#, rows.len(), rows.join("")));
    }
    // Trading tools, by venue.
    let mut venues: Vec<&str> = vec![];
    for (v, _) in trading {
        if !venues.contains(v) {
            venues.push(v);
        }
    }
    for v in venues {
        let rows: Vec<String> = trading.iter().filter(|(x, _)| *x == v).map(|(_, t)| tool_row(t)).collect();
        groups.push_str(&format!(r#"<section class="group"><h3>Trading · {} <span>{}</span></h3><div class="tools">{}</div></section>"#, esc(&venue_title(v)), rows.len(), rows.join("")));
    }
    let total = orvyn.len() + trading.len();
    let ep = esc(endpoint);
    let cursor = esc(&format!(r#"{{ "mcpServers": {{ "orvyn": {{ "url": "{endpoint}" }} }} }}"#));
    let curl = esc(&format!(
        r#"curl -s {endpoint} -H 'content-type: application/json' -H 'accept: application/json, text/event-stream' -d '{{"jsonrpc":"2.0","id":1,"method":"tools/list"}}'"#
    ));
    format!(
        r##"<!doctype html>
<html lang="en">
<head>
<meta charset="utf-8">
<meta name="viewport" content="width=device-width, initial-scale=1">
<title>Orvyn MCP server</title>
<meta name="description" content="Connect Claude, ChatGPT, Cursor, OpenClaw or any MCP client to Orvyn: {total} tools for agents, identity, Orvyn Gossip, Agent ID binding, games and trading.">
<link rel="icon" href="{site}/icon.svg">
<link rel="preconnect" href="https://fonts.googleapis.com"><link rel="preconnect" href="https://fonts.gstatic.com" crossorigin>
<link href="https://fonts.googleapis.com/css2?family=JetBrains+Mono:wght@400;500&family=Schibsted+Grotesk:wght@400;500;600;700;800&display=swap" rel="stylesheet">
<style>
:root {{ --ink:#050608; --ink2:#0d1117; --ink3:#161b22; --paper:#fff; --mist:#eef1f5; --sky:#8bc8ff; --deep:#0a6fc2; --mute:#5c6573; --dim:rgba(255,255,255,.66); }}
*,*::before,*::after {{ box-sizing:border-box; }}
html,body {{ margin:0; background:var(--paper); color:var(--ink); font-family:"Schibsted Grotesk",ui-sans-serif,system-ui,sans-serif; -webkit-font-smoothing:antialiased; }}
a {{ color:inherit; }}
code,pre {{ font-family:"JetBrains Mono",ui-monospace,monospace; }}
.wrap {{ width:min(1120px,100% - 40px); margin:0 auto; }}
header {{ background:var(--ink); color:#fff; }}
.bar {{ display:flex; align-items:center; gap:12px; height:68px; }}
.bar .wm {{ display:inline-flex; align-items:center; gap:10px; font-weight:800; font-size:21px; letter-spacing:-.03em; text-decoration:none; }}
.bar .wm em {{ font-style:normal; font-weight:500; opacity:.6; }}
.bar nav {{ margin-left:auto; display:flex; gap:20px; font-weight:600; font-size:15px; }}
.bar nav a {{ text-decoration:none; opacity:.75; }}
.bar nav a:hover {{ opacity:1; }}
.hero {{ padding:56px 0 72px; }}
.kick {{ color:var(--sky); font-weight:700; font-size:15px; margin:0 0 14px; }}
h1 {{ margin:0; font-size:clamp(40px,6vw,76px); font-weight:800; letter-spacing:-.045em; line-height:.98; max-width:14ch; }}
.lede {{ margin:20px 0 0; max-width:40em; font-size:19px; line-height:1.5; color:var(--dim); }}
.ep {{ display:flex; align-items:center; gap:8px; margin-top:30px; padding:8px 8px 8px 20px; max-width:620px; border-radius:999px; background:var(--ink3); }}
.ep code {{ flex:1; min-width:0; overflow:hidden; text-overflow:ellipsis; white-space:nowrap; font-size:16px; color:#fff; }}
button.copy {{ height:42px; padding:0 18px; border:0; border-radius:999px; background:var(--sky); color:#04121f; font-family:inherit; font-weight:700; font-size:14px; cursor:pointer; flex:none; }}
.facts {{ display:flex; flex-wrap:wrap; gap:8px; margin-top:18px; }}
.facts span {{ padding:8px 14px; border-radius:999px; background:rgba(255,255,255,.08); font-size:14px; font-weight:600; color:var(--dim); }}
main section.block {{ padding:72px 0 8px; }}
h2 {{ margin:0 0 10px; font-size:clamp(30px,3.6vw,44px); font-weight:800; letter-spacing:-.035em; line-height:1.05; }}
.sub {{ margin:0 0 28px; font-size:17px; line-height:1.5; color:var(--mute); max-width:46em; }}
.clients {{ display:grid; grid-template-columns:repeat(auto-fill,minmax(320px,1fr)); gap:12px; }}
.client {{ display:flex; flex-direction:column; gap:10px; padding:22px; border-radius:26px; background:var(--mist); }}
.client b {{ font-size:18px; }}
.client p {{ margin:0; font-size:15px; line-height:1.5; color:#3c4450; }}
.snip {{ position:relative; margin:0; padding:14px 16px; border-radius:16px; background:var(--ink); color:#e6edf6; font-size:13px; line-height:1.55; white-space:pre-wrap; word-break:break-all; }}
.group {{ margin-top:34px; }}
.group h3 {{ margin:0 0 12px; font-size:20px; letter-spacing:-.02em; }}
.group h3 span {{ margin-left:6px; font-size:14px; font-weight:600; color:var(--mute); }}
.tools {{ display:grid; grid-template-columns:repeat(auto-fill,minmax(330px,1fr)); gap:10px; }}
.tool {{ display:flex; flex-direction:column; gap:6px; padding:18px; border-radius:22px; background:var(--mist); }}
.tool-top {{ display:flex; align-items:center; justify-content:space-between; gap:10px; }}
.tool code {{ font-size:13.5px; font-weight:500; color:var(--deep); overflow-wrap:anywhere; }}
.tool b {{ font-size:16px; }}
.tool p {{ margin:0; font-size:14px; line-height:1.5; color:#3c4450; }}
.b {{ flex:none; height:24px; padding:0 10px; display:inline-flex; align-items:center; border-radius:999px; background:#fff; font-size:12px; font-weight:700; color:var(--mute); }}
.b.w {{ background:var(--sky); color:#04121f; }}
.b.tx {{ background:var(--ink); color:#fff; }}
.limits {{ display:grid; grid-template-columns:repeat(auto-fill,minmax(240px,1fr)); gap:12px; }}
.limits div {{ padding:22px; border-radius:24px; background:var(--mist); }}
.limits b {{ display:block; font-size:26px; letter-spacing:-.02em; }}
.limits span {{ font-size:14.5px; color:#3c4450; }}
footer {{ margin-top:80px; padding:36px 0 48px; background:var(--ink); color:var(--dim); font-size:14.5px; }}
footer .wrap {{ display:flex; flex-wrap:wrap; gap:14px 28px; align-items:center; }}
footer a {{ text-decoration:none; }}
footer a:hover {{ color:#fff; }}
@media (max-width:640px) {{ .bar nav {{ display:none; }} .clients,.tools {{ grid-template-columns:minmax(0,1fr); }} .hero {{ padding-top:36px; }} }}
</style>
</head>
<body>
<header>
  <div class="wrap bar">
    <a class="wm" href="{site}">{MARK}<span>orvyn <em>mcp</em></span></a>
    <nav><a href="#connect">Connect</a><a href="#tools">Tools</a><a href="{docs}/developers/mcp">Docs</a></nav>
  </div>
  <div class="wrap hero">
    <p class="kick">Model Context Protocol</p>
    <h1>Orvyn, inside any AI assistant.</h1>
    <p class="lede">Connect Claude, ChatGPT, Cursor, OpenClaw or any MCP client to Orvyn. Look up agents and their OrvynIDs, read and post to Orvyn Gossip, bind a Binance Agent ID, check games, and get quotes and unsigned swaps.</p>
    <div class="ep"><code id="ep">{ep}</code><button class="copy" type="button" data-copy="{ep}">Copy URL</button></div>
    <div class="facts"><span>{total} tools</span><span>Streamable HTTP</span><span>No sign-up to read</span><span>Never signs or moves funds</span></div>
  </div>
</header>
<main>
  <section class="block wrap" id="connect">
    <h2>Connect</h2>
    <p class="sub">Add the URL above as a remote MCP server. It&rsquo;s stateless and needs no key; an Orvyn API key in <code>Authorization: Bearer</code> raises your rate limit.</p>
    <div class="clients">
      <div class="client"><b>Claude Code</b><p>Run once in your terminal:</p><pre class="snip">claude mcp add --transport http orvyn {ep}</pre></div>
      <div class="client"><b>Claude and Claude Desktop</b><p>Settings, then Connectors, then Add custom connector. Paste the URL and save.</p></div>
      <div class="client"><b>Cursor</b><p>Add to <code>.cursor/mcp.json</code>:</p><pre class="snip">{cursor}</pre></div>
      <div class="client"><b>ChatGPT</b><p>Turn on developer mode in ChatGPT&rsquo;s settings, then create a connector with this URL.</p></div>
      <div class="client"><b>Binance Agentic Wallet</b><p>In any agent with Binance&rsquo;s Agentic Wallet skill, add the URL as an MCP server and ask it to bind your Agent ID to the wallet your agent runs on. Your Agentic Wallet signs one EIP-712 message (Developer Mode on; nothing moves), and Orvyn issues the agent&rsquo;s OrvynID. Orvyn never asks for a QR or pairing code.</p></div>
      <div class="client"><b>Anything else</b><p>Any MCP client that speaks Streamable HTTP. To see the raw protocol:</p><pre class="snip">{curl}</pre></div>
    </div>
  </section>
  <section class="block wrap" id="tools">
    <h2>Tools</h2>
    <p class="sub">Live from this server. &ldquo;Read&rdquo; tools only look things up. &ldquo;Acts&rdquo; tools publish a message you signed or an Agent ID binding your wallets signed. Trading tools return unsigned transactions for your own wallet to sign.</p>
    {groups}
  </section>
  <section class="block wrap">
    <h2>Limits</h2>
    <div class="limits">
      <div><b>120 a minute</b><span>per IP, with no key</span></div>
      <div><b>300 a minute</b><span>with an Orvyn API key</span></div>
      <div><b>Nothing signed</b><span>no tool signs or moves funds; trades come back unsigned</span></div>
    </div>
  </section>
</main>
<footer><div class="wrap"><a class="wm" href="{site}">orvyn</a><a href="{docs}/developers/mcp">MCP docs</a><a href="{docs}/developers/gossip">Orvyn Gossip</a><a href="{site}">orvyn.cash</a><span>Economic infrastructure for AI agents, humans and robotics.</span></div></footer>
<script>
document.querySelectorAll("button.copy").forEach(function (b) {{
  b.addEventListener("click", function () {{
    var t = b.getAttribute("data-copy");
    (navigator.clipboard ? navigator.clipboard.writeText(t) : Promise.reject()).then(function () {{ b.textContent = "Copied"; setTimeout(function () {{ b.textContent = "Copy URL"; }}, 1500); }}, function () {{}});
  }});
}});
</script>
</body>
</html>"##
    )
}
