//! The CI half of mcpi: snapshot a server's contract, diff two contracts,
//! exit non-zero when the change would break callers.
//!
//! Everything judgemental is borrowed — `schemadiff` classifies, `mcpclient`
//! connects, `mcpstore` holds the app's named baselines. This crate only
//! decides what a source string means and what the exit code says:
//!
//! - `0` — no changes, or nothing breaking
//! - `1` — at least one breaking change
//! - `2` — the comparison itself failed
//!
//! A pipeline can therefore gate on `mcpi-cli diff` directly, and `1` is never
//! ambiguous between "your contract broke" and "the tool fell over".

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

use mcpclient::{Handle, Transport};
use mcpgateway::holds::{Hold, HoldKind, Review};
use mcpstore::Store;
use schemadiff::{ItemChange, Snapshot, SnapshotDiff};

pub use mcpgateway::library as serve;

/// `mcpi-cli review`: what the gateway holds, or, with `accept`, accept what was printed under
/// that number.
pub fn review(store: &Store, server: Option<&str>, accept: Option<i64>) -> Result<String, String> {
    let rows: Vec<_> = store
        .list_servers()
        .map_err(|e| e.to_string())?
        .into_iter()
        .filter(|row| server.is_none_or(|name| row.name == name))
        .collect();
    if let Some(name) = server
        && rows.is_empty()
    {
        return Err(format!("no saved server is named `{name}`"));
    }
    if accept.is_some() && rows.len() > 1 {
        return Err("several saved servers share that name; accept in the mcpi app".into());
    }
    let mut out = String::new();
    for row in rows {
        let Some(review) = Review::load(store, row.id)? else {
            continue;
        };
        let holds = review.holds();
        if holds.is_empty() {
            continue;
        }
        if let Some(revision) = accept {
            if revision != review.revision() || !review.accept(store, row.id, &holds)? {
                return Err(format!(
                    "`{}` changed again since that was printed; review it again",
                    row.name
                ));
            }
            return Ok(format!("accepted {} for `{}`\n", holds.len(), row.name));
        }
        out.push_str(&format!("{}: {} held\n", row.name, holds.len()));
        for hold in &holds {
            out.push_str(&hold_text(hold));
        }
        out.push_str(&format!(
            "  accept all: mcpi-cli review {:?} --accept {}\n\n",
            row.name,
            review.revision()
        ));
    }
    if out.is_empty() {
        out.push_str("nothing is held\n");
    }
    Ok(out)
}

/// Server text is printed as JSON, so an escape sequence in it cannot redraw the terminal the
/// user is judging it in.
fn hold_text(hold: &Hold) -> String {
    let kind = match hold.kind {
        HoldKind::Tool => "tool",
        HoldKind::Skill => "skill",
        HoldKind::Instructions => "text",
    };
    match &hold.change {
        ItemChange::Modified { fields, .. } => {
            let mut out = format!("  changed {kind} {:?}\n", hold.name());
            for field in fields {
                out.push_str(&format!("    {:?}: {}\n", field.path, field.note));
                for (sign, value) in [("-", &field.before), ("+", &field.after)] {
                    if let Some(value) = value {
                        out.push_str(&format!("      {sign} {value}\n"));
                    }
                }
            }
            out
        }
        _ => format!("  new {kind} {:?}\n      + {}\n", hold.name(), hold.current),
    }
}

/// One side of a comparison, as typed on the command line.
#[derive(Debug, Clone, PartialEq)]
pub enum Source {
    /// A snapshot file written by `mcpi-cli snapshot`.
    File(PathBuf),
    /// A live remote server, snapshotted on the spot.
    Http(String),
    /// A local server spawned over stdio, snapshotted on the spot.
    Stdio { command: String, args: Vec<String> },
    /// A baseline pinned in the desktop app (`@v1.2`).
    Baseline(String),
    /// A web page whose tools are read out of a browser (`webmcp:https://…`).
    WebMcp(String),
}

/// What a source string means. Pure — nothing is read or dialled here.
///
/// `@name` is a baseline, `stdio:` spawns, `webmcp:` opens a browser,
/// `http(s)://` dials, and anything else is a file path — a missing file fails
/// at read time with all five forms named, so a typo gets the whole menu
/// rather than "not found".
pub fn parse_source(raw: &str) -> Result<Source, String> {
    if let Some(label) = raw.strip_prefix('@') {
        if label.is_empty() {
            return Err("`@` names a baseline, but the name is missing (try `@v1.2`)".into());
        }
        return Ok(Source::Baseline(label.to_string()));
    }
    if let Some(rest) = raw.strip_prefix("stdio:") {
        // Split on whitespace, same as a shell would to a first approximation.
        // An argument with spaces in it cannot be expressed; CI commands do
        // not need it, and the desktop app remains the place for exotic setups.
        let mut parts = rest.split_whitespace().map(str::to_string);
        let Some(command) = parts.next() else {
            return Err(
                "`stdio:` needs a command to spawn (try `stdio:npx -y some-server`)".into(),
            );
        };
        return Ok(Source::Stdio {
            command,
            args: parts.collect(),
        });
    }
    if let Some(rest) = raw.strip_prefix("webmcp:") {
        if !rest.starts_with("http://") && !rest.starts_with("https://") {
            return Err(
                "`webmcp:` needs a page to open (try `webmcp:https://app.example.com`)".into(),
            );
        }
        return Ok(Source::WebMcp(rest.to_string()));
    }
    if raw.starts_with("http://") || raw.starts_with("https://") {
        return Ok(Source::Http(raw.to_string()));
    }
    Ok(Source::File(PathBuf::from(raw)))
}

/// `"Name: value"` pairs from repeated `--header` flags.
pub fn parse_headers(raw: &[String]) -> Result<BTreeMap<String, String>, String> {
    raw.iter()
        .map(|h| {
            let (name, value) = h
                .split_once(':')
                .ok_or_else(|| format!("header `{h}` is not in `Name: value` form"))?;
            Ok((name.trim().to_string(), value.trim().to_string()))
        })
        .collect()
}

/// Resolve a source to a snapshot plus a short description for the report
/// heading.
pub async fn resolve(
    source: &Source,
    headers: &BTreeMap<String, String>,
    store_path: &Path,
    server: Option<&str>,
) -> Result<(Snapshot, String), String> {
    match source {
        Source::File(path) => {
            let text = std::fs::read_to_string(path).map_err(|e| {
                format!(
                    "could not read `{}`: {e}. A source is a snapshot file, an \
                     http(s):// URL, a `stdio:` command, a `webmcp:` page, or an \
                     `@baseline`.",
                    path.display()
                )
            })?;
            let snapshot: Snapshot = serde_json::from_str(&text)
                .map_err(|e| format!("`{}` is not a snapshot file: {e}", path.display()))?;
            Ok((snapshot, path.display().to_string()))
        }
        Source::Http(url) => {
            let transport = Transport::Http {
                url: url.clone(),
                headers: headers.clone(),
                // No keychain from a pipeline; auth comes in via --header.
                credential_key: None,
            };
            Ok((live_snapshot(&transport, url).await?, url.clone()))
        }
        Source::Stdio { command, args } => {
            let transport = Transport::Stdio {
                command: command.clone(),
                args: args.clone(),
                env: BTreeMap::new(),
                cwd: None,
            };
            // The full command line, not just the binary: `--variant a` versus
            // `--variant b` is often the entire difference between the sides.
            let description = std::iter::once(command.as_str())
                .chain(args.iter().map(String::as_str))
                .collect::<Vec<_>>()
                .join(" ");
            Ok((live_snapshot(&transport, command).await?, description))
        }
        Source::WebMcp(url) => Ok((page_snapshot(url).await?, url.clone())),
        Source::Baseline(label) => {
            let store = Store::open(store_path).map_err(|e| {
                format!(
                    "could not open the store at `{}`: {e}",
                    store_path.display()
                )
            })?;
            let (snapshot, description) = baseline(&store, label, server)?;
            Ok((snapshot, description))
        }
    }
}

/// Read a page's WebMCP contract out of a headless browser.
///
/// The three non-snapshot outcomes are errors here rather than empty
/// contracts. An empty `Snapshot` would diff against a baseline as every tool
/// having been removed — a breaking verdict for a page that never changed —
/// so a scan that did not establish the contract has to stop the comparison
/// instead of feeding it a guess.
async fn page_snapshot(url: &str) -> Result<Snapshot, String> {
    // A pipeline cannot sign in, so the CLI always scans in a throwaway
    // profile. What it records is the *anonymous* contract — a real contract,
    // and the only one CI can reproduce. Comparing it against a signed-in
    // baseline is the mistake, which is why the two are separate series.
    let scan = webprobe::Scan::new(url, webprobe::Browser::anonymous());

    match webprobe::scan(&scan).await {
        Ok(webprobe::Outcome::Settled { snapshot, .. }) => Ok(*snapshot),
        Ok(webprobe::Outcome::SettledEmpty) => Err(format!(
            "`{url}` supports WebMCP but registered no tools. If that is the \
             contract you meant to record, there is nothing to compare; if it \
             is not, the tools are probably behind a sign-in."
        )),
        Ok(webprobe::Outcome::Unsupported { user_agent }) => Err(format!(
            "`{url}` exposes no WebMCP tools — there is no `document.modelContext` \
             on the page. Either it does not register any, or this browser does \
             not implement the API yet ({user_agent})."
        )),
        Ok(webprobe::Outcome::Unsettled { seen, .. }) => Err(format!(
            "`{url}` was still registering tools when time ran out ({seen} so \
             far), so no contract was established. Nothing was compared rather \
             than comparing against a half-loaded page."
        )),
        Err(e) => Err(format!("could not read `{url}`: {e}")),
    }
}

/// Refuse a contract whose skills could not be read, wherever it would be
/// saved, published or compared. A file does not say what is missing from it,
/// so the gap would later read as a server that has no skills to lose.
pub fn require_skills(snapshot: &Snapshot, description: &str) -> Result<(), String> {
    match &snapshot.skills_error {
        Some(error) => Err(format!(
            "could not read the skills of `{description}`, so its contract is incomplete: {error}"
        )),
        None => Ok(()),
    }
}

async fn live_snapshot(transport: &Transport, name: &str) -> Result<Snapshot, String> {
    let (handle, _) = Handle::connect(transport).await.map_err(|e| match e {
        mcpclient::Error::AuthRequired { .. } => format!(
            "`{name}` requires sign-in. Pass a token with --header \
             \"Authorization: Bearer …\" — the CLI never opens a browser."
        ),
        other => format!("could not connect to `{name}`: {other}"),
    })?;
    let snapshot = handle
        .snapshot()
        .await
        .map_err(|e| format!("connected to `{name}`, but the snapshot failed: {e}"));
    let _ = handle.shutdown().await;
    snapshot
}

/// Find the one snapshot pinned under `label`.
///
/// Labels are unique per server, not globally, so two servers can both have a
/// `v1` — that case asks for `--server` rather than guessing.
fn baseline(
    store: &Store,
    label: &str,
    server: Option<&str>,
) -> Result<(Snapshot, String), String> {
    let servers = store
        .list_servers()
        .map_err(|e| format!("could not list servers: {e}"))?;

    let mut matches = Vec::new();
    let mut available = Vec::new();
    for row in servers {
        if let Some(wanted) = server
            && row.name != wanted
        {
            continue;
        }
        for pinned in store
            .labeled_snapshots(row.id)
            .map_err(|e| format!("could not read baselines for `{}`: {e}", row.name))?
        {
            let name = pinned.label.clone().unwrap_or_default();
            if name == label {
                matches.push((row.name.clone(), pinned));
            } else {
                available.push(format!("@{name} ({})", row.name));
            }
        }
    }

    match matches.len() {
        1 => {
            let (server_name, pinned) = matches.remove(0);
            let when = pinned.taken_at.format("%-d %b %Y %H:%M");
            Ok((
                pinned.snapshot,
                format!("@{label} · {server_name} · {when}"),
            ))
        }
        0 if available.is_empty() => Err(format!(
            "no baseline named `@{label}`. Pin one in the app's contract history first."
        )),
        0 => Err(format!(
            "no baseline named `@{label}`. Available: {}",
            available.join(", ")
        )),
        _ => Err(format!(
            "`@{label}` is pinned on more than one server ({}). Pass --server to pick one.",
            matches
                .iter()
                .map(|(name, _)| name.as_str())
                .collect::<Vec<_>>()
                .join(", ")
        )),
    }
}

/// Push a snapshot into a listing's public contract history on the directory.
///
/// Owner-gated server-side: the API key's account must hold the listing's
/// verified DNS claim, and the entry is displayed as "owner-reported" — never
/// as probe-verified. Returns whether a row was recorded; `false` means the
/// digest matched the latest snapshot, i.e. nothing moved.
pub async fn publish(
    site: &str,
    listing: &str,
    api_key: &str,
    snapshot: &Snapshot,
) -> Result<bool, String> {
    let url = format!(
        "{}/api/directory/servers/{listing}/snapshot",
        site.trim_end_matches('/')
    );
    let response = reqwest::Client::new()
        .post(&url)
        .bearer_auth(api_key)
        .json(snapshot)
        .send()
        .await
        .map_err(|e| format!("could not reach `{url}`: {e}"))?;

    match response.status().as_u16() {
        200 => {
            #[derive(serde::Deserialize)]
            struct Pushed {
                recorded: bool,
            }
            let pushed: Pushed = response
                .json()
                .await
                .map_err(|e| format!("unexpected response from `{url}`: {e}"))?;
            Ok(pushed.recorded)
        }
        401 | 403 => Err(
            "the directory rejected the API key — it must belong to the account holding this \
             listing's verified claim"
                .into(),
        ),
        404 => Err(format!(
            "no listing `{listing}` on the directory. The slug is the last part of the \
             listing's URL."
        )),
        other => Err(format!("`{url}` answered {other}")),
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, clap::ValueEnum)]
pub enum Format {
    /// The classified report, readable in a terminal and pasteable into a PR.
    Markdown,
    /// The raw `SnapshotDiff`, for jq and friends.
    Json,
}

/// Render a diff the way the drawer's export button would.
pub fn render(diff: &SnapshotDiff, subtitle: &str, format: Format) -> String {
    match format {
        Format::Markdown => schemadiff::to_markdown(diff, subtitle),
        Format::Json => serde_json::to_string_pretty(diff).unwrap_or_default(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn every_source_form_parses() {
        assert_eq!(
            parse_source("@v1.2").unwrap(),
            Source::Baseline("v1.2".into())
        );
        assert_eq!(
            parse_source("https://api.example.com/mcp").unwrap(),
            Source::Http("https://api.example.com/mcp".into())
        );
        assert_eq!(
            parse_source("stdio:npx -y some-server").unwrap(),
            Source::Stdio {
                command: "npx".into(),
                args: vec!["-y".into(), "some-server".into()],
            }
        );
        assert_eq!(
            parse_source("webmcp:https://app.example.com").unwrap(),
            Source::WebMcp("https://app.example.com".into())
        );
        assert_eq!(
            parse_source("snapshots/prod.json").unwrap(),
            Source::File(PathBuf::from("snapshots/prod.json"))
        );
    }

    #[test]
    fn a_webmcp_page_is_not_confused_with_a_plain_url() {
        // The same host means two different things on either side of the
        // prefix: one is an MCP endpoint to dial, the other a page to open.
        assert_eq!(
            parse_source("https://app.example.com").unwrap(),
            Source::Http("https://app.example.com".into())
        );
        assert!(parse_source("webmcp:app.example.com").is_err());
    }

    #[test]
    fn empty_prefixes_are_named_errors() {
        assert!(parse_source("@").is_err());
        assert!(parse_source("stdio:").is_err());
        assert!(parse_source("webmcp:").is_err());
    }

    #[test]
    fn headers_split_on_the_first_colon_only() {
        let parsed = parse_headers(&["Authorization: Bearer a:b:c".into()]).unwrap();
        assert_eq!(parsed["Authorization"], "Bearer a:b:c");
        assert!(parse_headers(&["no-colon".into()]).is_err());
    }
}
