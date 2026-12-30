//! Web capabilities — search, browser automation, X/Twitter search.

use anyhow::{Context, Result};
use std::sync::{Mutex, OnceLock};

use crate::tools::Tool;
use serde_json::json;
use tungstenite::{Message as WsMsg, connect};

// ─── Web Search ─────────────────────────────────────────────────────────────

pub struct WebSearchTool;

impl Tool for WebSearchTool {
    fn name(&self) -> &str {
        "web"
    }
    fn description(&self) -> &str {
        "Web search and scraping. Args: <query> or --scrape <url> [--max-results <n>]"
    }
    fn execute(&self, args: &str) -> Result<String> {
        if let Some(url) = args.strip_prefix("--scrape ") {
            scrape_url(url.trim())
        } else {
            web_search(args.trim())
        }
    }
}

pub fn web_search(query: &str) -> Result<String> {
    if query.is_empty() {
        return Ok("Usage: web <search query>".to_string());
    }

    // DuckDuckGo HTML — returns real results without JS rendering or captcha.
    match duckduckgo_search(query) {
        Ok(results) if !results.starts_with("No results") => return Ok(results),
        Ok(_) => {}
        Err(e) => {
            return Err(anyhow::anyhow!(
                "Search failed: {}. Try browser --navigate to search directly.",
                e
            ));
        }
    }

    Err(anyhow::anyhow!(
        "No results found. Try a different query or use browser --navigate to search directly."
    ))
}

/// Search via DuckDuckGo HTML interface — no JS, no captcha, clean results.
fn duckduckgo_search(query: &str) -> Result<String> {
    let url = format!(
        "https://html.duckduckgo.com/html/?q={}",
        urlencoding::encode(query)
    );
    let body = fetch_text(&url)?;
    parse_duckduckgo_results(query, &body)
}

/// Parse DuckDuckGo HTML results.
/// Results are in `.result` divs with `.result__a` (title+link) and `.result__snippet` (description).
fn parse_duckduckgo_results(query: &str, body: &str) -> Result<String> {
    use regex::Regex;

    // Extract title and link from result__a
    let title_re = Regex::new(r#"class="result__a" href="([^"]+)"[^>]*>([^<]+)"#)
        .expect("DuckDuckGo title regex compilation failed");

    // Extract snippet from result__snippet
    let snippet_re = Regex::new(r#"class="result__snippet"[^>]*>([^<]+)"#)
        .expect("DuckDuckGo snippet regex compilation failed");

    let titles: Vec<(String, String)> = title_re
        .captures_iter(body)
        .filter_map(|cap| {
            let href = cap.get(1)?.as_str();
            let title = strip_html_tags(cap.get(2)?.as_str());
            // DuckDuckGo redirects through their own URL — extract the real URL
            let real_url = extract_ddg_url(href);
            Some((title.trim().to_string(), real_url))
        })
        .filter(|(t, _)| !t.is_empty() && t.len() > 3)
        .take(10)
        .collect();

    let snippets: Vec<String> = snippet_re
        .captures_iter(body)
        .map(|cap| {
            let s = strip_html_tags(cap.get(1).map(|m| m.as_str()).unwrap_or(""));
            if s.len() > 300 {
                crate::utils::truncate_str(&s, 300)
            } else {
                s
            }
        })
        .take(10)
        .collect();

    if titles.is_empty() {
        // Check if we got a "no results" page or were blocked
        if body.contains("No results") || body.contains("no results") {
            return Ok(format!("No results found for '{}'", query));
        }
        if body.contains("captcha") || body.contains("CAPTCHA") {
            return Err(anyhow::anyhow!(
                "DuckDuckGo served a captcha. Try again later or use browser --navigate."
            ));
        }
        return Ok(format!("No results found for '{}'", query));
    }

    let max = titles.len().min(10);
    let mut lines = vec![format!("Search results for '{}':", query)];
    for (i, title) in titles.iter().enumerate().take(max) {
        lines.push(format!("{}. {}\n   {}", i + 1, title.0, title.1));
        if let Some(snippet) = snippets.get(i)
            && !snippet.is_empty()
        {
            lines.push(format!("   {}", snippet));
        }
    }

    Ok(lines.join("\n"))
}

/// Extract the real URL from DuckDuckGo's redirect URL.
fn extract_ddg_url(href: &str) -> String {
    // href looks like: //duckduckgo.com/l/?uddg=https%3A%2F%2Fexample.com&amp;rut=...
    if let Some(start) = href.find("uddg=") {
        let after = &href[start + 5..];
        let end = after.find('&').unwrap_or(after.len());
        let encoded = &after[..end];
        return urlencoding::decode(encoded)
            .unwrap_or(std::borrow::Cow::Borrowed(encoded))
            .to_string();
    }
    href.to_string()
}

fn scrape_url(url: &str) -> Result<String> {
    let body = fetch_text(url)?;
    let text = strip_html_tags(&body);
    let truncated = if text.len() > 8000 {
        format!(
            "{}...\n[truncated {} chars]",
            crate::utils::truncate_str(&text, 8000),
            text.len() - 8000
        )
    } else {
        text
    };
    Ok(format!("Scraped {}:\n{}", url, truncated))
}

// ─── Browser Automation (CDP via headless Chromium) ────────────────────────

static CDP_SESSION: Mutex<Option<CdpSession>> = Mutex::new(None);

struct CdpSession {
    ws: tungstenite::WebSocket<tungstenite::stream::MaybeTlsStream<std::net::TcpStream>>,
    cmd_id: u64,
    _child: crate::process::ManagedChild,
}

impl CdpSession {
    fn send_cmd(&mut self, method: &str, params: serde_json::Value) -> Result<serde_json::Value> {
        self.cmd_id += 1;
        let id = self.cmd_id;
        let msg = json!({"id": id, "method": method, "params": params});
        self.ws
            .send(WsMsg::Text(msg.to_string().into()))
            .context("CDP send failed")?;
        loop {
            let resp = self.ws.read().context("CDP read failed")?;
            if let WsMsg::Text(text) = resp {
                let v: serde_json::Value =
                    serde_json::from_str(&text).context("CDP parse failed")?;
                if let Some(msg_id) = v.get("id").and_then(|i| i.as_u64())
                    && msg_id == id
                {
                    return Ok(v);
                }
            }
        }
    }
}

fn get_cdp_session() -> Result<std::sync::MutexGuard<'static, Option<CdpSession>>> {
    let mut guard = CDP_SESSION.lock().expect("CDP session mutex poisoned");
    // A browser that crashed or was closed is started again.
    if let Some(session) = guard.as_mut()
        && session.send_cmd("Browser.getVersion", json!({})).is_err()
    {
        *guard = None;
    }
    if guard.is_none() {
        let port = 9222u16 + (std::process::id() % 100) as u16;
        let mut command = std::process::Command::new(chromium_path());
        command
            .args([
                "--headless",
                "--disable-gpu",
                "--no-sandbox",
                &format!("--remote-debugging-port={}", port),
                "about:blank",
            ])
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null());
        let child = crate::process::spawn(&mut command).context("Failed to start Chromium")?;

        std::thread::sleep(std::time::Duration::from_millis(800));
        let json_url = format!("http://localhost:{}/json", port);
        let resp = http_client()
            .get(&json_url)
            .send()
            .context("Failed to connect to Chrome DevTools")?;
        let body = resp.text()?;
        let pages: Vec<serde_json::Value> = serde_json::from_str(&body)?;
        let ws_url = pages
            .first()
            .and_then(|p| p["webSocketDebuggerUrl"].as_str())
            .ok_or_else(|| anyhow::anyhow!("No debuggable page found"))?;

        let (ws, _) = connect(ws_url).context("CDP WebSocket connection failed")?;
        if let tungstenite::stream::MaybeTlsStream::Plain(stream) = ws.get_ref() {
            stream.set_read_timeout(Some(std::time::Duration::from_secs(30)))?;
            stream.set_write_timeout(Some(std::time::Duration::from_secs(30)))?;
        }
        *guard = Some(CdpSession {
            ws,
            cmd_id: 0,
            _child: child,
        });
    }
    Ok(guard)
}

pub(crate) fn close_browser_session() {
    if let Ok(mut guard) = CDP_SESSION.try_lock() {
        guard.take();
    }
}

fn chromium_path() -> &'static str {
    if std::path::Path::new("/usr/bin/chromium").exists() {
        "/usr/bin/chromium"
    } else if std::path::Path::new("/usr/bin/google-chrome").exists() {
        "/usr/bin/google-chrome"
    } else {
        "chromium"
    }
}

pub struct BrowserTool;

impl Tool for BrowserTool {
    fn name(&self) -> &str {
        "browser"
    }
    fn description(&self) -> &str {
        "Headless browser (Chromium CDP). Args: --navigate <url> | --snapshot [url] | --click <selector> | --type <selector> <text>"
    }
    fn execute(&self, args: &str) -> Result<String> {
        let parts: Vec<&str> = args.splitn(2, ' ').collect();
        let cmd = parts.first().copied().unwrap_or("");
        let rest = parts.get(1).unwrap_or(&"").trim();
        match cmd {
            "--navigate" => browser_navigate(rest),
            "--snapshot" => browser_snapshot(rest),
            "--screenshot" => browser_snapshot(rest),
            "--click" => browser_click(rest),
            "--type" => browser_type(rest),
            _ => Ok(format!(
                "Usage: browser --navigate <url> | --snapshot [url] | --click <selector> | --type <selector> <text>\n\nChrome CDP: {}",
                chromium_path()
            )),
        }
    }
}

/// Refuse what was just read when the browser is on a page it must not open.
/// Chromium follows redirects, links and scripts by itself, so the address
/// that was asked for says little about the one it ended on. To be called
/// after the read: a page that is fine now may have been left meanwhile, but
/// the metadata service does not send the browser anywhere else.
fn refuse_forbidden_page(session: &mut CdpSession) -> Result<()> {
    let result = session.send_cmd(
        "Runtime.evaluate",
        json!({ "expression": "location.href", "returnByValue": true }),
    )?;
    let url = result["result"]["result"]["value"].as_str().unwrap_or("");
    // Chromium's own page for a site it could not load.
    if url.starts_with("chrome-error://") {
        return Ok(());
    }
    let Err(reason) = check_navigate_url(url) else {
        return Ok(());
    };
    let _ = session.send_cmd("Page.navigate", json!({ "url": "about:blank" }));
    Err(reason.context("the page led to an address the browser may not open"))
}

fn browser_navigate(url: &str) -> Result<String> {
    if url.is_empty() {
        return Err(anyhow::anyhow!("Usage: browser --navigate <url>"));
    }
    check_navigate_url(url)?;
    let mut guard = get_cdp_session()?;
    let s = guard
        .as_mut()
        .ok_or_else(|| anyhow::anyhow!("No CDP session"))?;

    s.send_cmd("Page.enable", json!({}))?;
    s.send_cmd("Page.navigate", json!({"url": url}))?;
    std::thread::sleep(std::time::Duration::from_millis(2000));

    let result = s.send_cmd("Runtime.evaluate", json!({
        "expression": "document.body ? document.body.innerText : document.documentElement.innerText",
        "returnByValue": true
    }))?;
    refuse_forbidden_page(s)?;

    let text = result["result"]["result"]["value"]
        .as_str()
        .unwrap_or("(no text content)");

    let truncated = if text.len() > 6000 {
        format!(
            "{}...\n[truncated {} chars]",
            crate::utils::truncate_str(text, 6000),
            text.len() - 6000
        )
    } else {
        text.to_string()
    };
    Ok(format!("Navigated to {}\n{}", url, truncated))
}

fn browser_snapshot(url_or_empty: &str) -> Result<String> {
    if !url_or_empty.is_empty() {
        check_navigate_url(url_or_empty)?;
    }
    let mut guard = get_cdp_session()?;
    let s = guard
        .as_mut()
        .ok_or_else(|| anyhow::anyhow!("No CDP session"))?;

    if !url_or_empty.is_empty() {
        s.send_cmd("Page.navigate", json!({"url": url_or_empty}))?;
        std::thread::sleep(std::time::Duration::from_millis(2000));
    }

    let result = s.send_cmd(
        "Page.captureScreenshot",
        json!({
            "format": "png",
            "clip": {"x": 0, "y": 0, "width": 1280, "height": 900, "scale": 1}
        }),
    )?;
    refuse_forbidden_page(s)?;

    let b64 = result["result"]["data"]
        .as_str()
        .ok_or_else(|| anyhow::anyhow!("No screenshot data"))?;

    let data_url = format!("data:image/png;base64,{}", b64);
    let size_kb = (b64.len() * 3 / 4) / 1024;
    Ok(format!(
        "Screenshot captured (~{}KB, 1280x900).\n\n--- VISION DATA URL ---\n{}\n\nInclude this data URL as an image attachment for vision analysis.",
        size_kb, data_url
    ))
}

fn browser_click(selector: &str) -> Result<String> {
    if selector.is_empty() {
        return Err(anyhow::anyhow!("Usage: browser --click <css_selector>"));
    }
    let mut guard = get_cdp_session()?;
    let s = guard
        .as_mut()
        .ok_or_else(|| anyhow::anyhow!("No CDP session"))?;

    // Escape single quotes and backslashes for JS string
    let escaped = selector.replace('\\', "\\\\").replace('\'', "\\'");
    let js = format!(
        "(() => {{ const el = document.querySelector('{}'); if (el) {{ el.click(); return 'clicked'; }} return 'not found'; }})()",
        escaped
    );
    let result = s.send_cmd(
        "Runtime.evaluate",
        json!({
            "expression": js,
            "returnByValue": true
        }),
    )?;

    let status = result["result"]["result"]["value"]
        .as_str()
        .unwrap_or("unknown");

    std::thread::sleep(std::time::Duration::from_millis(500));
    refuse_forbidden_page(s)?;
    Ok(format!(
        "Clicked '{}': {}. Use --snapshot to see the result.",
        selector, status
    ))
}

fn browser_type(args: &str) -> Result<String> {
    let parts: Vec<&str> = args.splitn(2, ' ').collect();
    let selector = parts.first().unwrap_or(&"").trim();
    let text = parts.get(1).unwrap_or(&"").trim();
    if selector.is_empty() {
        return Err(anyhow::anyhow!(
            "Usage: browser --type <css_selector> <text>"
        ));
    }
    let mut guard = get_cdp_session()?;
    let s = guard
        .as_mut()
        .ok_or_else(|| anyhow::anyhow!("No CDP session"))?;

    let escaped_sel = selector.replace('\\', "\\\\").replace('\'', "\\'");
    let escaped_text = text.replace('\\', "\\\\").replace('\'', "\\'");
    let js = format!(
        "(() => {{ const el = document.querySelector('{}'); if (!el) return 'not found'; el.focus(); el.value = '{}'; el.dispatchEvent(new Event('input', {{ bubbles: true }})); return 'typed'; }})()",
        escaped_sel, escaped_text
    );
    let result = s.send_cmd(
        "Runtime.evaluate",
        json!({
            "expression": js,
            "returnByValue": true
        }),
    )?;

    let status = result["result"]["result"]["value"]
        .as_str()
        .unwrap_or("unknown");

    Ok(format!(
        "Typed '{}' into '{}': {}. Use --snapshot to see the result.",
        text, selector, status
    ))
}

// ─── X / Twitter Search ─────────────────────────────────────────────────────

pub struct XSearchTool;

impl Tool for XSearchTool {
    fn name(&self) -> &str {
        "x_search"
    }
    fn description(&self) -> &str {
        "Search X (Twitter) posts. Args: <query> [--from-date YYYY-MM-DD] [--to-date YYYY-MM-DD]"
    }
    fn execute(&self, args: &str) -> Result<String> {
        if args.trim().is_empty() {
            return Ok(
                "Usage: x_search <query> [--from-date YYYY-MM-DD] [--to-date YYYY-MM-DD]"
                    .to_string(),
            );
        }
        Ok(format!(
            "X Search for '{}':\n\nNote: X/Twitter search requires API credentials. \
            Set XAI_API_KEY or configure SuperGrok OAuth. \
            Use `hermes tools enable x_search` to activate if using Hermes Agent. \
            For native search, consider using `web` tool with 'site:twitter.com {}'",
            args, args
        ))
    }
}

// ─── Shared HTTP Client ─────────────────────────────────────────────────────

static HTTP_CLIENT: OnceLock<reqwest::blocking::Client> = OnceLock::new();

fn http_client() -> &'static reqwest::blocking::Client {
    HTTP_CLIENT.get_or_init(|| {
        reqwest::blocking::Client::builder()
            .timeout(std::time::Duration::from_secs(30))
            .user_agent("Mozilla/5.0 (X11; Linux x86_64) AppleWebKit/537.36 (KHTML, like Gecko) Chrome/125.0.0.0 Safari/537.36")
            .default_headers({
                let mut headers = reqwest::header::HeaderMap::new();
                headers.insert(
                    reqwest::header::ACCEPT,
                    reqwest::header::HeaderValue::from_static("text/html,application/xhtml+xml,application/xml;q=0.9,*/*;q=0.8"),
                );
                headers.insert(
                    reqwest::header::ACCEPT_LANGUAGE,
                    reqwest::header::HeaderValue::from_static("en-US,en;q=0.9"),
                );
                headers
            })
            // Re-check every redirect hop: a public URL must not bounce the
            // fetch to the cloud metadata service or a file.
            .redirect(reqwest::redirect::Policy::custom(|attempt| {
                if attempt.previous().len() >= 10 {
                    attempt.error("too many redirects")
                } else if let Err(e) = check_fetch_url(attempt.url().as_str()) {
                    attempt.error(e.to_string())
                } else {
                    attempt.follow()
                }
            }))
            .build()
            .expect("Failed to build HTTP client")
    })
}

/// Whether an address must never be fetched by an agent tool: link-local
/// (incl. the 169.254.169.254 / fd00:ec2::254 cloud metadata services),
/// unspecified, multicast and broadcast. Loopback and private LAN addresses
/// stay reachable on purpose (local dev servers); the terminal tool can
/// reach them anyway.
pub(crate) fn blocked_fetch_ip(ip: std::net::IpAddr) -> bool {
    use std::net::IpAddr;
    match ip {
        IpAddr::V4(v4) => {
            v4.is_link_local()
                || v4.is_unspecified()
                || v4.is_multicast()
                || v4.is_broadcast()
                // 100.100.100.200: Alibaba Cloud metadata.
                || v4.octets() == [100, 100, 100, 200]
        }
        IpAddr::V6(v6) => {
            if let Some(v4) = v6.to_ipv4_mapped() {
                return blocked_fetch_ip(IpAddr::V4(v4));
            }
            let seg = v6.segments();
            v6.is_unspecified()
                || v6.is_multicast()
                || (seg[0] & 0xffc0) == 0xfe80
                // fd00:ec2::254: AWS IMDS over IPv6.
                || v6 == std::net::Ipv6Addr::new(0xfd00, 0xec2, 0, 0, 0, 0, 0, 0x254)
        }
    }
}

/// Refuse a URL an agent tool must not fetch: any scheme but http/https,
/// and hosts that are or resolve to a [`blocked_fetch_ip`].
pub(crate) fn check_fetch_url(raw: &str) -> Result<()> {
    let url = reqwest::Url::parse(raw.trim()).with_context(|| format!("invalid URL: {raw}"))?;
    match url.scheme() {
        "http" | "https" => {}
        other => anyhow::bail!("refusing to fetch {other}: URLs (only http and https)"),
    }
    let host = url
        .host_str()
        .ok_or_else(|| anyhow::anyhow!("URL has no host: {raw}"))?;
    let bare = host.trim_start_matches('[').trim_end_matches(']');
    let lower = bare.to_ascii_lowercase();
    if lower == "metadata.google.internal" || lower == "metadata" {
        anyhow::bail!("refusing to fetch the cloud metadata service ({host})");
    }
    if let Ok(ip) = bare.parse::<std::net::IpAddr>() {
        if blocked_fetch_ip(ip) {
            anyhow::bail!("refusing to fetch {ip}: link-local / metadata / non-routable address");
        }
        return Ok(());
    }
    use std::net::ToSocketAddrs;
    let port = url.port_or_known_default().unwrap_or(80);
    if let Ok(addrs) = (bare, port).to_socket_addrs() {
        for addr in addrs {
            if blocked_fetch_ip(addr.ip()) {
                anyhow::bail!(
                    "refusing to fetch {host}: it resolves to {} (link-local / metadata / non-routable)",
                    addr.ip()
                );
            }
        }
    }
    Ok(())
}

/// Browser navigation targets: http/https (checked like [`check_fetch_url`])
/// and `about:blank`. `file:`, `chrome:`, `devtools:`, `view-source:`,
/// `data:` and `javascript:` would read local files or drive the browser.
pub(crate) fn check_navigate_url(raw: &str) -> Result<()> {
    let trimmed = raw.trim();
    if trimmed.eq_ignore_ascii_case("about:blank") {
        return Ok(());
    }
    check_fetch_url(trimmed)
}

fn fetch_text(url: &str) -> Result<String> {
    check_fetch_url(url)?;
    let resp = http_client()
        .get(url)
        .send()
        .with_context(|| format!("HTTP request failed for {}", url))?;
    let text = resp.text().context("Failed to read response body")?;
    Ok(text)
}

fn strip_html_tags(html: &str) -> String {
    let mut result = String::with_capacity(html.len());
    let mut in_tag = false;
    for ch in html.chars() {
        if ch == '<' {
            in_tag = true;
        } else if ch == '>' {
            in_tag = false;
        } else if !in_tag {
            result.push(ch);
        }
    }
    result.split_whitespace().collect::<Vec<_>>().join(" ")
}

#[cfg(test)]
mod url_guard_tests {
    use super::*;

    #[test]
    fn metadata_and_local_files_are_refused() {
        for url in [
            "http://169.254.169.254/latest/meta-data/iam/security-credentials/",
            "http://[fd00:ec2::254]/latest/meta-data/",
            "http://[::ffff:169.254.169.254]/",
            "http://metadata.google.internal/computeMetadata/v1/",
            "http://100.100.100.200/latest/meta-data/",
            "http://0.0.0.0:8080/",
            "file:///etc/passwd",
            "ftp://example.com/x",
            "gopher://127.0.0.1:6379/_",
            "not a url",
        ] {
            assert!(check_fetch_url(url).is_err(), "{url} must be refused");
        }
        for url in [
            "file:///home/u/.ssh/id_rsa",
            "chrome://settings",
            "javascript:alert(1)",
            "data:text/html,x",
            "view-source:http://x.test",
        ] {
            assert!(check_navigate_url(url).is_err(), "{url} must be refused");
        }
    }

    /// A browser that says it is on `at`, and the methods it was sent.
    fn browser_on(at: &'static str) -> (CdpSession, std::thread::JoinHandle<Vec<String>>) {
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let address = listener.local_addr().unwrap();
        let server = std::thread::spawn(move || {
            let (stream, _) = listener.accept().unwrap();
            let mut ws = tungstenite::accept(stream).unwrap();
            let mut methods = Vec::new();
            while let Ok(WsMsg::Text(text)) = ws.read() {
                let call: serde_json::Value = serde_json::from_str(&text).unwrap();
                methods.push(call["method"].as_str().unwrap().to_string());
                let reply = json!({"id": call["id"], "result": {"result": {"value": at}}});
                ws.send(WsMsg::Text(reply.to_string().into())).unwrap();
            }
            methods
        });
        let (ws, _) = connect(format!("ws://{address}")).unwrap();
        let mut stand_in = std::process::Command::new("git");
        stand_in
            .arg("--version")
            .stdout(std::process::Stdio::null());
        let session = CdpSession {
            ws,
            cmd_id: 0,
            _child: crate::process::spawn(&mut stand_in).unwrap(),
        };
        (session, server)
    }

    #[test]
    fn a_page_reached_by_redirect_is_checked_too() {
        let (mut session, server) = browser_on("http://169.254.169.254/latest/meta-data/");
        let error = refuse_forbidden_page(&mut session).unwrap_err();
        assert!(
            format!("{error:#}").contains("169.254.169.254"),
            "{error:#}"
        );
        drop(session);
        // And it is left, so that a later screenshot does not show it.
        assert_eq!(
            server.join().unwrap(),
            ["Runtime.evaluate", "Page.navigate"]
        );

        for fine in [
            "http://127.0.0.1:3000/",
            "about:blank",
            "chrome-error://chromewebdata/",
        ] {
            let (mut session, server) = browser_on(fine);
            assert!(refuse_forbidden_page(&mut session).is_ok(), "{fine}");
            drop(session);
            assert_eq!(server.join().unwrap(), ["Runtime.evaluate"]);
        }
    }

    #[test]
    fn public_and_local_dev_urls_are_allowed() {
        for url in [
            "https://93.184.215.14/",
            "http://127.0.0.1:3000/",
            "http://[::1]:8080/",
            "http://192.168.1.10/",
        ] {
            assert!(check_fetch_url(url).is_ok(), "{url} must be allowed");
        }
        assert!(check_navigate_url("about:blank").is_ok());
        assert!(check_navigate_url("http://localhost:5173/").is_ok());
    }
}
