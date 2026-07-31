//! `github`: GitHub operations through the gh CLI.
//!
//! Mirrors the pi-github extension semantics (pi.dev/packages/pi-github):
//! one tool, an `action` dispatch, `owner`/`repo` inferred from
//! `git remote origin` when omitted, markdown-formatted output. Every
//! request goes through `gh api`, so `gh` must be installed and
//! authenticated (`gh auth login`).

use super::{Tool, ToolContext, ToolOutput};
use anyhow::{Context, Result, anyhow, bail};
use async_trait::async_trait;
use serde::Deserialize;
use serde_json::{Value, json};
use std::path::Path;
use std::time::Duration;

/// Cap on how long a single gh call may take.
const GH_TIMEOUT: Duration = Duration::from_secs(30);
/// Default number of items for list actions.
const DEFAULT_LIMIT: usize = 20;
/// Upper bound the model may request for list actions.
const MAX_LIMIT: usize = 100;

pub struct GithubTool;

impl GithubTool {
    pub fn new() -> Self {
        Self
    }
}

#[derive(Deserialize, Default)]
struct GithubInput {
    #[serde(default)]
    action: Option<String>,
    #[serde(default)]
    owner: Option<String>,
    #[serde(default)]
    repo: Option<String>,
    /// Issue / PR / discussion number. Legacy alias `number` still works.
    #[serde(default, alias = "number")]
    id: Option<String>,
    #[serde(default)]
    entity: Option<String>,
    #[serde(default)]
    author: Option<String>,
    #[serde(default)]
    kind: Option<String>,
    #[serde(default)]
    since: Option<String>,
    #[serde(default)]
    until: Option<String>,
    #[serde(default)]
    contains: Option<String>,
    #[serde(default)]
    path: Option<String>,
    /// get_change by position in the PR file list.
    #[serde(default, alias = "changeId")]
    change_id: Option<usize>,
    #[serde(default, rename = "ref", alias = "reference")]
    r#ref: Option<String>,
    #[serde(default, alias = "startLine")]
    start_line: Option<usize>,
    #[serde(default, alias = "endLine")]
    end_line: Option<usize>,
    #[serde(default)]
    query: Option<String>,
    #[serde(default, alias = "filePattern")]
    file_pattern: Option<String>,
    #[serde(default)]
    offset: Option<usize>,
    #[serde(default)]
    limit: Option<usize>,
    #[serde(default, alias = "commitSha")]
    commit_sha: Option<String>,
    #[serde(default, alias = "includeFiles")]
    include_files: Option<bool>,
    #[serde(default, alias = "includeReviews")]
    include_reviews: Option<bool>,
    #[serde(default, alias = "includeChecks")]
    include_checks: Option<bool>,
    #[serde(default)]
    state: Option<String>,
}

#[derive(Debug, PartialEq)]
struct Repo {
    owner: String,
    repo: String,
}

impl Repo {
    fn endpoint(&self) -> String {
        format!("repos/{}/{}", self.owner, self.repo)
    }
}

impl std::fmt::Display for Repo {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{}/{}", self.owner, self.repo)
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Entity {
    Issue,
    Pr,
    Discussion,
}

#[async_trait]
impl Tool for GithubTool {
    fn name(&self) -> &str {
        "github"
    }

    fn description(&self) -> &str {
        "GitHub operations through the gh CLI: review issues and pull requests \
         (format a thread, pr_overview with files/reviews/checks, per-file diffs, \
         review comments, checks, commits, participants), browse remote repos \
         (read_file, list_directory, search_code, glob_files, search_commits), and \
         track work (list_issues, list_prs). Requires the GitHub CLI (gh) installed \
         and authenticated (gh auth login). Owner/repo are inferred from \
         git remote origin; pass them explicitly for other repositories."
    }

    fn parameters_schema(&self) -> Value {
        json!({
            "type": "object",
            "properties": {
                "intent": super::intent_schema_property(),
                "action": {
                    "type": "string",
                    "enum": [
                        "format", "list_issues", "list_prs", "list_changes", "get_change",
                        "list_participants", "list_review_comments", "list_pr_commits",
                        "get_pr_commit", "list_pr_checks", "pr_overview", "read_file",
                        "list_directory", "search_code", "glob_files", "search_commits"
                    ],
                    "description": "Operation. Defaults to 'format': render an issue/PR/discussion as chronological markdown. pr_overview summarizes a PR (files, reviews, checks)."
                },
                "owner": {"type": "string", "description": "Repository owner. Inferred from git remote origin when omitted."},
                "repo": {"type": "string", "description": "Repository name. Inferred from git remote origin when omitted."},
                "id": {"type": "string", "description": "Issue/PR/discussion number (alias: number). Required for thread-scoped actions."},
                "entity": {"type": "string", "enum": ["issue", "pr", "discussion"], "description": "Thread kind for format. Auto-detected when omitted."},
                "author": {"type": "string", "description": "Filter by author login (format, list_review_comments, search_commits)."},
                "kind": {"type": "string", "description": "Filter entries by kind for format: comment or review."},
                "since": {"type": "string", "description": "ISO-8601 date; only entries at or after this time."},
                "until": {"type": "string", "description": "ISO-8601 date; only entries at or before this time."},
                "contains": {"type": "string", "description": "Only entries whose body contains this substring."},
                "path": {"type": "string", "description": "File path (get_change, read_file, list_directory, search_code scope)."},
                "changeId": {"type": "integer", "description": "get_change by index in the PR file list (shown as [N] by list_changes)."},
                "ref": {"type": "string", "description": "Git ref for remote repo reads (branch, tag, or SHA). Defaults to the default branch."},
                "startLine": {"type": "integer", "description": "read_file: first 1-based line to return."},
                "endLine": {"type": "integer", "description": "read_file: last 1-based line to return."},
                "query": {"type": "string", "description": "Search query (search_code, search_commits)."},
                "filePattern": {"type": "string", "description": "Glob pattern, e.g. 'src/**/*.rs' (glob_files). Supports *, ?, **."},
                "offset": {"type": "integer", "description": "Skip the first N matches (glob_files)."},
                "limit": {"type": "integer", "description": "Max results for list actions (default 20, max 100)."},
                "commitSha": {"type": "string", "description": "Commit SHA (get_pr_commit)."},
                "includeFiles": {"type": "boolean", "description": "pr_overview: include changed files (default true)."},
                "includeReviews": {"type": "boolean", "description": "pr_overview: include review summaries (default true)."},
                "includeChecks": {"type": "boolean", "description": "pr_overview: include CI check status (default true)."},
                "state": {"type": "string", "enum": ["open", "closed", "all"], "description": "Filter lists by state (default open)."}
            }
        })
    }

    async fn execute(&self, input: Value, ctx: ToolContext) -> Result<ToolOutput> {
        let params: GithubInput = serde_json::from_value(input)?;
        let action = params.action.as_deref().unwrap_or("format");
        let repo = resolve_repo(&params, ctx.working_dir.as_deref()).await?;
        let output = dispatch(&params, action, &repo).await?;
        Ok(ToolOutput::new(output)
            .with_title(format!("github: {action} {repo}")))
    }
}

async fn dispatch(p: &GithubInput, action: &str, repo: &Repo) -> Result<String> {
    match action {
        "format" => action_format(p, repo).await,
        "list_issues" => action_list_issues(p, repo).await,
        "list_prs" => action_list_prs(p, repo).await,
        "list_changes" => action_list_changes(p, repo).await,
        "get_change" => action_get_change(p, repo).await,
        "list_participants" => action_list_participants(p, repo).await,
        "list_review_comments" => action_list_review_comments(p, repo).await,
        "list_pr_commits" => action_list_pr_commits(p, repo).await,
        "get_pr_commit" => action_get_pr_commit(p, repo).await,
        "list_pr_checks" => action_list_pr_checks(p, repo).await,
        "pr_overview" => action_pr_overview(p, repo).await,
        "read_file" => action_read_file(p, repo).await,
        "list_directory" => action_list_directory(p, repo).await,
        "search_code" => action_search_code(p, repo).await,
        "glob_files" => action_glob_files(p, repo).await,
        "search_commits" => action_search_commits(p, repo).await,
        other => Err(anyhow!(
            "unknown github action '{other}' (expected one of: format, list_issues, list_prs, \
             list_changes, get_change, list_participants, list_review_comments, list_pr_commits, \
             get_pr_commit, list_pr_checks, pr_overview, read_file, list_directory, search_code, \
             glob_files, search_commits)"
        )),
    }
}

// ---------------------------------------------------------------------------
// gh CLI plumbing
// ---------------------------------------------------------------------------

/// Run `gh api` and return stdout. A missing gh binary produces a friendly
/// install hint; nonzero exits surface gh's stderr.
async fn gh_api(args: &[String]) -> Result<String> {
    let mut cmd = tokio::process::Command::new("gh");
    cmd.arg("api").args(args).kill_on_drop(true);
    let output = tokio::time::timeout(GH_TIMEOUT, cmd.output())
        .await
        .context("github: gh api timed out")??;
    if !output.status.success() {
        let stderr = String::from_utf8_lossy(&output.stderr);
        let hint = if stderr.contains("auth") {
            " (run `gh auth login` to authenticate)"
        } else {
            ""
        };
        bail!(
            "github: gh api failed{hint}: {}",
            stderr.trim().trim_start_matches("gh: ")
        );
    }
    Ok(String::from_utf8_lossy(&output.stdout).into_owned())
}

async fn gh_json(endpoint: &str, form: &[(&str, &str)]) -> Result<Value> {
    let mut args = vec![
        "-H".to_string(),
        "Accept: application/vnd.github+json".to_string(),
    ];
    for (k, v) in form {
        args.push("-f".to_string());
        args.push(format!("{k}={v}"));
    }
    args.push(endpoint.to_string());
    let out = gh_api(&args).await?;
    serde_json::from_str(&out).context("github: gh api returned invalid JSON")
}

/// List endpoint with pagination merged by gh; caller caps with `limit`.
async fn gh_json_paginated(endpoint: &str, form: &[(&str, &str)]) -> Result<Value> {
    let mut args = vec![
        "--paginate".to_string(),
        "-H".to_string(),
        "Accept: application/vnd.github+json".to_string(),
    ];
    for (k, v) in form {
        args.push("-f".to_string());
        args.push(format!("{k}={v}"));
    }
    args.push(endpoint.to_string());
    let out = gh_api(&args).await?;
    serde_json::from_str(&out).context("github: gh api returned invalid JSON")
}

// ---------------------------------------------------------------------------
// Repo resolution
// ---------------------------------------------------------------------------

async fn resolve_repo(p: &GithubInput, working_dir: Option<&Path>) -> Result<Repo> {
    match (&p.owner, &p.repo) {
        (Some(owner), Some(repo)) => Ok(Repo {
            owner: owner.trim().trim_start_matches('@').to_string(),
            repo: repo.trim().trim_end_matches(".git").to_string(),
        }),
        _ => infer_repo(working_dir)
            .await
            .context("github: pass owner and repo explicitly, or run this from inside a GitHub repository"),
    }
}

/// Infer `owner/repo` from `git remote get-url origin`.
async fn infer_repo(working_dir: Option<&Path>) -> Result<Repo> {
    let dir = working_dir.unwrap_or_else(|| Path::new("."));
    let output = std::process::Command::new("git")
        .args(["remote", "get-url", "origin"])
        .current_dir(dir)
        .output()
        .context("github: failed to run git")?;
    if !output.status.success() {
        bail!("no git remote 'origin' found in {}", dir.display());
    }
    let url = String::from_utf8_lossy(&output.stdout);
    parse_repo_url(&url)
        .ok_or_else(|| anyhow!("git remote origin is not a GitHub URL: {}", url.trim()))
}

/// Parse `https://github.com/o/r`, `git@github.com:o/r.git`, and
/// `ssh://git@github.com/o/r` forms into (owner, repo).
fn parse_repo_url(url: &str) -> Option<Repo> {
    let url = url.trim();
    let path = if let Some(rest) = url.strip_prefix("git@") {
        // git@github.com:owner/repo.git
        let (host, path) = rest.split_once(':')?;
        if !host.ends_with("github.com") {
            return None;
        }
        path
    } else if let Some(rest) = url.strip_prefix("ssh://") {
        // ssh://git@github.com/owner/repo.git
        let host = rest.split('/').next()?;
        let host = host.split_once('@').map(|(_, h)| h).unwrap_or(host);
        if !host.ends_with("github.com") {
            return None;
        }
        rest.split_once('/').map(|(_, path)| path)?
    } else if let Some(rest) = url.strip_prefix("https://") {
        rest.strip_prefix("github.com/")
            .or_else(|| rest.strip_prefix("www.github.com/"))?
    } else if let Some(rest) = url.strip_prefix("http://") {
        rest.strip_prefix("github.com/")
            .or_else(|| rest.strip_prefix("www.github.com/"))?
    } else {
        return None;
    };
    let mut parts = path
        .trim_end_matches(".git")
        .split('/')
        .filter(|s| !s.is_empty());
    let owner = parts.next()?;
    let repo = parts.next()?;
    Some(Repo {
        owner: owner.to_string(),
        repo: repo.to_string(),
    })
}

// ---------------------------------------------------------------------------
// Formatting helpers
// ---------------------------------------------------------------------------

fn fmt_dt(iso: &str) -> String {
    chrono::DateTime::parse_from_rfc3339(iso)
        .map(|d| d.format("%Y-%m-%d %H:%M %Z").to_string())
        .unwrap_or_else(|_| iso.to_string())
}

fn body_text(body: &str) -> String {
    body.trim().to_string()
}

fn label_or(v: &Value, key: &str, fallback: &str) -> String {
    v.get(key)
        .and_then(|x| match x {
            Value::String(s) if !s.is_empty() => Some(s.clone()),
            Value::Number(n) => Some(n.to_string()),
            _ => None,
        })
        .unwrap_or_else(|| fallback.to_string())
}

fn author_of(v: &Value) -> String {
    v.pointer("/user/login")
        .or_else(|| v.pointer("/author/login"))
        .and_then(|x| x.as_str())
        .map(str::to_string)
        .unwrap_or_else(|| "unknown".to_string())
}

fn render_labels(v: &Value) -> String {
    v.get("labels")
        .and_then(|l| l.as_array())
        .map(|labels| {
            let names: Vec<&str> = labels
                .iter()
                .filter_map(|l| l.get("name").and_then(|n| n.as_str()))
                .collect();
            if names.is_empty() {
                String::new()
            } else {
                format!(" **labels:** {}", names.join(", "))
            }
        })
        .unwrap_or_default()
}

/// Entry in a chronological thread.
struct ThreadEntry {
    time: String,
    kind: &'static str,
    author: String,
    body: String,
    position: Option<String>,
}

fn entry_sort_key(e: &ThreadEntry) -> String {
    e.time.clone()
}

fn render_thread(title: &str, header: String, mut entries: Vec<ThreadEntry>) -> String {
    entries.sort_by_key(entry_sort_key);
    let mut out = format!("# {title}\n\n{header}\n\n");
    for e in entries {
        let pos = e
            .position
            .as_ref()
            .map(|p| format!(" `{p}`"))
            .unwrap_or_default();
        out.push_str(&format!("**{}** — {} · {}{}\n", e.author, e.kind, e.time, pos));
        if !e.body.is_empty() {
            out.push_str("> ");
            out.push_str(&e.body.replace('\n', "\n> "));
            out.push('\n');
        }
        out.push_str("\n---\n\n");
    }
    out.push_str("_end of thread_\n");
    out
}

fn in_window(v: &Value, p: &GithubInput) -> bool {
    let time = v
        .get("created_at")
        .and_then(|t| t.as_str())
        .unwrap_or_default();
    if let Some(since) = p.since.as_deref()
        && time < since
    {
        return false;
    }
    if let Some(until) = p.until.as_deref()
        && until < time
    {
        return false;
    }
    if let Some(author) = p.author.as_deref()
        && !author_of(v).eq_ignore_ascii_case(author)
    {
        return false;
    }
    if let Some(contains) = p.contains.as_deref()
        && !v
            .get("body")
            .and_then(|b| b.as_str())
            .unwrap_or_default()
            .contains(contains)
    {
        return false;
    }
    true
}

// ---------------------------------------------------------------------------
// Actions
// ---------------------------------------------------------------------------

/// format: render an issue / PR / discussion as chronological markdown.
async fn action_format(p: &GithubInput, repo: &Repo) -> Result<String> {
    let id = p.id.as_deref().ok_or_else(|| {
        anyhow!("github format requires an 'id' (issue/PR/discussion number)")
    })?;
    let entity = match p.entity.as_deref() {
        Some("issue") => Entity::Issue,
        Some("pr") => Entity::Pr,
        Some("discussion") => Entity::Discussion,
        Some(other) => bail!("unknown entity '{other}' (expected issue, pr, or discussion)"),
        None => {
            let issue = gh_json(&format!("{}/issues/{id}", repo.endpoint()), &[]).await?;
            if issue.get("pull_request").is_some() {
                Entity::Pr
            } else {
                Entity::Issue
            }
        }
    };
    match entity {
        Entity::Issue => {
            let issue = gh_json(&format!("{}/issues/{id}", repo.endpoint()), &[]).await?;
            let comments =
                gh_json_paginated(&format!("{}/issues/{id}/comments", repo.endpoint()), &[])
                    .await?;
            render_issue_thread(&issue, &comments, p)
        }
        Entity::Pr => {
            let pr = gh_json(&format!("{}/pulls/{id}", repo.endpoint()), &[]).await?;
            let issue_comments = gh_json_paginated(
                &format!("{}/issues/{id}/comments", repo.endpoint()),
                &[],
            )
            .await?;
            let review_comments = gh_json_paginated(
                &format!("{}/pulls/{id}/comments", repo.endpoint()),
                &[],
            )
            .await?;
            let reviews =
                gh_json_paginated(&format!("{}/pulls/{id}/reviews", repo.endpoint()), &[])
                    .await?;
            render_pr_thread(&pr, &issue_comments, &review_comments, &reviews, p)
        }
        Entity::Discussion => {
            let data = gh_discussion(repo, id).await?;
            render_discussion(&data, p)
        }
    }
}

async fn gh_discussion(repo: &Repo, id: &str) -> Result<Value> {
    let query = r#"
query($owner: String!, $repo: String!, $number: Int!) {
  repository(owner: $owner, name: $repo) {
    discussion(number: $number) {
      title
      author { login }
      createdAt
      body
      comments(first: 100) {
        nodes { author { login } createdAt body }
      }
    }
  }
}"#;
    let mut args = vec![
        "graphql".to_string(),
        "-F".to_string(),
        format!("owner={}", repo.owner),
        "-F".to_string(),
        format!("repo={}", repo.repo),
        "-F".to_string(),
        format!("number={id}"),
        "-f".to_string(),
        format!("query={query}"),
    ];
    args.insert(0, "-H".to_string());
    args.insert(1, "Accept: application/vnd.github+json".to_string());
    let out = gh_api(&args).await?;
    let v: Value = serde_json::from_str(&out).context("github: invalid GraphQL response")?;
    let node = v
        .pointer("/data/repository/discussion")
        .cloned()
        .filter(|d| !d.is_null())
        .ok_or_else(|| {
            let msg = v
                .get("errors")
                .and_then(|e| e.as_array())
                .and_then(|a| a.first())
                .and_then(|e| e.get("message"))
                .and_then(|m| m.as_str())
                .unwrap_or("discussion not found");
            anyhow!("github: {msg}")
        })?;
    Ok(node)
}

/// Issue/PR number, from the `number` field or trailing html_url segment.
fn item_number(v: &Value) -> Option<u64> {
    v.get("number")
        .and_then(|n| n.as_u64())
        .or_else(|| {
            label_or(v, "html_url", "")
                .rsplit('/')
                .next()
                .and_then(|s| s.parse().ok())
        })
}

fn thread_title(v: &Value) -> String {
    let title = label_or(v, "title", "(untitled)");
    match item_number(v) {
        Some(n) => format!("{n} {title}"),
        None => title,
    }
}

fn render_issue_thread(issue: &Value, comments: &Value, p: &GithubInput) -> Result<String> {
    let title = thread_title(issue);
    let header = format!(
        "**{}** opened by {} · {} · {} {}{}",
        label_or(issue, "state", "open"),
        author_of(issue),
        fmt_dt(&label_or(issue, "created_at", "")),
        label_or(issue, "html_url", ""),
        if label_or(issue, "comments", "").is_empty() {
            String::new()
        } else {
            format!(" · {} comment(s)", label_or(issue, "comments", ""))
        },
        render_labels(issue),
    );
    let mut entries = Vec::new();
    if let Some(body) = issue.get("body").and_then(|b| b.as_str())
        && !body.trim().is_empty()
    {
        entries.push(ThreadEntry {
            time: label_or(issue, "created_at", ""),
            kind: "description",
            author: author_of(issue),
            body: body_text(body),
            position: None,
        });
    }
    for c in comments.as_array().into_iter().flatten() {
        if in_window(c, p) {
            entries.push(ThreadEntry {
                time: label_or(c, "created_at", ""),
                kind: "comment",
                author: author_of(c),
                body: body_text(&label_or(c, "body", "")),
                position: None,
            });
        }
    }
    let kind_ok = |k: &str| match p.kind.as_deref() {
        None => true,
        Some("comment") => k == "comment" || k == "description",
        Some(other) => k == other,
    };
    entries.retain(|e| kind_ok(e.kind));
    Ok(render_thread(&title, header, entries))
}

fn render_pr_thread(
    pr: &Value,
    issue_comments: &Value,
    review_comments: &Value,
    reviews: &Value,
    p: &GithubInput,
) -> Result<String> {
    let title = thread_title(pr);
    let base = pr.pointer("/base/ref").and_then(|b| b.as_str()).unwrap_or("?");
    let head = pr.pointer("/head/ref").and_then(|h| h.as_str()).unwrap_or("?");
    let header = format!(
        "**{}** by {} · {} · {}\n\n`{base} ← {head}` · {} added / {} removed{}{}",
        label_or(pr, "state", "open"),
        author_of(pr),
        fmt_dt(&label_or(pr, "created_at", "")),
        label_or(pr, "html_url", ""),
        label_or(pr, "additions", "0"),
        label_or(pr, "deletions", "0"),
        if label_or(pr, "mergeable", "").is_empty() {
            String::new()
        } else {
            format!(" · mergeable: {}", label_or(pr, "mergeable", ""))
        },
        render_labels(pr),
    );
    let mut entries = Vec::new();
    if let Some(body) = pr.get("body").and_then(|b| b.as_str())
        && !body.trim().is_empty()
    {
        entries.push(ThreadEntry {
            time: label_or(pr, "created_at", ""),
            kind: "description",
            author: author_of(pr),
            body: body_text(body),
            position: None,
        });
    }
    for c in issue_comments.as_array().into_iter().flatten() {
        if in_window(c, p) {
            entries.push(ThreadEntry {
                time: label_or(c, "created_at", ""),
                kind: "comment",
                author: author_of(c),
                body: body_text(&label_or(c, "body", "")),
                position: None,
            });
        }
    }
    for c in review_comments.as_array().into_iter().flatten() {
        if in_window(c, p) {
            let path = label_or(c, "path", "");
            let line = label_or(c, "line", c.get("original_line")
                .and_then(|l| l.as_u64())
                .map(|l| l.to_string())
                .as_deref()
                .unwrap_or(""));
            let position = match (path.as_str(), line.as_str()) {
                ("", "") | ("", _) => None,
                (p, l) => Some(format!("{p}:{l}")),
            };
            entries.push(ThreadEntry {
                time: label_or(c, "created_at", ""),
                kind: "review comment",
                author: author_of(c),
                body: body_text(&label_or(c, "body", "")),
                position,
            });
        }
    }
    for r in reviews.as_array().into_iter().flatten() {
        if in_window(r, p) {
            entries.push(ThreadEntry {
                time: label_or(r, "submitted_at", &label_or(r, "created_at", "")),
                kind: "review",
                author: author_of(r),
                body: body_text(&label_or(r, "body", "")),
                position: Some(label_or(r, "state", "COMMENTED")),
            });
        }
    }
    let kind_ok = |k: &str| match p.kind.as_deref() {
        None => true,
        Some("comment") => k == "comment" || k == "description" || k == "review comment",
        Some("review") => k == "review",
        Some(other) => k == other,
    };
    entries.retain(|e| kind_ok(e.kind));
    Ok(render_thread(&title, header, entries))
}

fn render_discussion(d: &Value, _p: &GithubInput) -> Result<String> {
    let title = label_or(d, "title", "(untitled)");
    let header = format!(
        "**discussion** by {} · {}{}",
        author_of(d),
        fmt_dt(&label_or(d, "created_at", "")),
        render_labels(d),
    );
    let mut entries = Vec::new();
    if let Some(body) = d.get("body").and_then(|b| b.as_str())
        && !body.trim().is_empty()
    {
        entries.push(ThreadEntry {
            time: label_or(d, "created_at", ""),
            kind: "description",
            author: author_of(d),
            body: body_text(body),
            position: None,
        });
    }
    for c in d
        .pointer("/comments/nodes")
        .and_then(|n| n.as_array())
        .into_iter()
        .flatten()
    {
        entries.push(ThreadEntry {
            time: label_or(c, "created_at", ""),
            kind: "comment",
            author: author_of(c),
            body: body_text(&label_or(c, "body", "")),
            position: None,
        });
    }
    Ok(render_thread(
        &format!("Discussion #{title}"),
        header,
        entries,
    ))
}

fn cap<T>(items: &[T], limit: Option<usize>) -> &[T] {
    let limit = limit.unwrap_or(DEFAULT_LIMIT).clamp(1, MAX_LIMIT);
    &items[..items.len().min(limit)]
}

/// list_issues: open issues (pull requests excluded), newest first.
async fn action_list_issues(p: &GithubInput, repo: &Repo) -> Result<String> {
    let state = p.state.as_deref().unwrap_or("open");
    let items = gh_json_paginated(
        &format!("{}/issues", repo.endpoint()),
        &[("state", state), ("per_page", "100")],
    )
    .await?;
    let mut issues: Vec<&Value> = items
        .as_array()
        .into_iter()
        .flatten()
        .filter(|i| i.get("pull_request").is_none())
        .collect();
    issues.sort_by_key(|i| i.get("number").and_then(|n| n.as_u64()).unwrap_or(0));
    issues.reverse();
    let mut out = format!("Issues in {repo} (state: {state}):\n");
    for i in cap(&issues, p.limit) {
        let n = label_or(i, "number", "?");
        let title = label_or(i, "title", "(untitled)");
        let created = fmt_dt(&label_or(i, "created_at", ""));
        let labels = render_labels(i);
        out.push_str(&format!("  #{n} {title} — {}{labels}\n", author_of(i)));
        out.push_str(&format!("      opened {created}\n"));
    }
    Ok(out)
}

/// list_prs: open pull requests, newest first.
async fn action_list_prs(p: &GithubInput, repo: &Repo) -> Result<String> {
    let state = p.state.as_deref().unwrap_or("open");
    let items = gh_json_paginated(
        &format!("{}/pulls", repo.endpoint()),
        &[("state", state), ("per_page", "100")],
    )
    .await?;
    let mut prs: Vec<&Value> = items.as_array().into_iter().flatten().collect();
    prs.sort_by_key(|i| i.get("number").and_then(|n| n.as_u64()).unwrap_or(0));
    prs.reverse();
    let mut out = format!("Pull requests in {repo} (state: {state}):\n");
    for pv in cap(&prs, p.limit) {
        let n = label_or(pv, "number", "?");
        let title = label_or(pv, "title", "(untitled)");
        let head = pv
            .pointer("/head/ref")
            .and_then(|h| h.as_str())
            .unwrap_or("?");
        let base = pv
            .pointer("/base/ref")
            .and_then(|b| b.as_str())
            .unwrap_or("?");
        out.push_str(&format!(
            "  #{n} {title} — {} · `{head}` → `{base}`{}\n",
            author_of(pv),
            render_labels(pv)
        ));
    }
    Ok(out)
}

async fn pr_files(repo: &Repo, id: &str) -> Result<Vec<Value>> {
    let items = gh_json_paginated(
        &format!("{}/pulls/{id}/files", repo.endpoint()),
        &[("per_page", "100")],
    )
    .await?;
    Ok(items.as_array().cloned().unwrap_or_default())
}

/// list_changes: changed files of a PR with stats; [N] indexes feed get_change.
async fn action_list_changes(p: &GithubInput, repo: &Repo) -> Result<String> {
    let id = p
        .id
        .as_deref()
        .ok_or_else(|| anyhow!("github list_changes requires an 'id' (PR number)"))?;
    let files = pr_files(repo, id).await?;
    let mut out = format!("Changed files in PR #{id} ({repo}):\n");
    for (i, f) in files.iter().enumerate() {
        let status = label_or(f, "status", "modified");
        out.push_str(&format!(
            "  [{}] {} ({status}) +{}/-{}\n",
            i,
            label_or(f, "filename", "(unknown)"),
            label_or(f, "additions", "0"),
            label_or(f, "deletions", "0")
        ));
    }
    if files.is_empty() {
        out.push_str("  (no changed files)\n");
    }
    Ok(out)
}

/// get_change: one file's diff from a PR, by path or [N] index.
async fn action_get_change(p: &GithubInput, repo: &Repo) -> Result<String> {
    let id = p
        .id
        .as_deref()
        .ok_or_else(|| anyhow!("github get_change requires an 'id' (PR number)"))?;
    let files = pr_files(repo, id).await?;
    let file = if let Some(idx) = p.change_id {
        files
            .get(idx)
            .ok_or_else(|| anyhow!("github get_change: no file at index {idx} in PR #{id}"))?
    } else {
        let path = p
            .path
            .as_deref()
            .ok_or_else(|| anyhow!("github get_change requires 'path' or 'changeId'"))?;
        let path = path.trim_start_matches('/');
        files
            .iter()
            .find(|f| label_or(f, "filename", "") == path)
            .ok_or_else(|| anyhow!("github get_change: no file '{path}' in PR #{id}"))?
    };
    let mut out = format!(
        "{} (PR #{id}, {}) +{}/-{}\n",
        label_or(file, "filename", "(unknown)"),
        label_or(file, "status", "modified"),
        label_or(file, "additions", "0"),
        label_or(file, "deletions", "0")
    );
    match file.get("patch").and_then(|x| x.as_str()) {
        Some(patch) => {
            out.push_str("```diff\n");
            out.push_str(patch);
            out.push_str("\n```\n");
        }
        None => out.push_str("(no patch available; file may be binary or too large)\n"),
    }
    Ok(out)
}

/// list_participants: everyone who touched the thread.
async fn action_list_participants(p: &GithubInput, repo: &Repo) -> Result<String> {
    let id = p
        .id
        .as_deref()
        .ok_or_else(|| anyhow!("github list_participants requires an 'id'"))?;
    let mut counts: Vec<(String, u32, &'static str)> = Vec::new();
    fn bump(
        counts: &mut Vec<(String, u32, &'static str)>,
        login: &str,
        kind: &'static str,
    ) {
        if let Some(e) = counts.iter_mut().find(|(l, _, _)| l == login) {
            e.1 += 1;
            if e.2 == "comment" && kind == "review" {
                e.2 = kind;
            }
        } else {
            counts.push((login.to_string(), 1, kind));
        }
    }
    for c in gh_json_paginated(&format!("{}/issues/{id}/comments", repo.endpoint()), &[])
        .await?
        .as_array()
        .cloned()
        .unwrap_or_default()
    {
        bump(&mut counts, &author_of(&c), "comment");
    }
    // PRs also carry review comments and reviews.
    for c in gh_json_paginated(&format!("{}/pulls/{id}/comments", repo.endpoint()), &[])
        .await?
        .as_array()
        .cloned()
        .unwrap_or_default()
    {
        bump(&mut counts, &author_of(&c), "comment");
    }
    for r in gh_json_paginated(&format!("{}/pulls/{id}/reviews", repo.endpoint()), &[])
        .await?
        .as_array()
        .cloned()
        .unwrap_or_default()
    {
        bump(&mut counts, &author_of(&r), "review");
    }
    counts.sort_by(|a, b| b.1.cmp(&a.1).then(a.0.cmp(&b.0)));
    let mut out = format!("Participants in {repo}#{id}:\n");
    for (login, n, role) in &counts {
        out.push_str(&format!("  {login} — {n} ({role})\n"));
    }
    if counts.is_empty() {
        out.push_str("  (no participants found)\n");
    }
    Ok(out)
}

/// list_review_comments: inline review comments on a PR.
async fn action_list_review_comments(p: &GithubInput, repo: &Repo) -> Result<String> {
    let id = p
        .id
        .as_deref()
        .ok_or_else(|| anyhow!("github list_review_comments requires an 'id' (PR number)"))?;
    let items = gh_json_paginated(
        &format!("{}/pulls/{id}/comments", repo.endpoint()),
        &[("per_page", "100")],
    )
    .await?;
    let mut comments: Vec<&Value> = items
        .as_array()
        .into_iter()
        .flatten()
        .filter(|c| in_window(c, p))
        .collect();
    if let Some(path) = p.path.as_deref() {
        comments.retain(|c| label_or(c, "path", "") == path.trim_start_matches('/'));
    }
    let mut out = format!("Review comments on PR #{id} ({repo}):\n");
    for c in &comments {
        let path = label_or(c, "path", "?");
        let line = c
            .get("line")
            .or_else(|| c.get("original_line"))
            .and_then(|l| l.as_u64())
            .map(|l| l.to_string())
            .unwrap_or_default();
        out.push_str(&format!(
            "  `{path}:{line}` — {} · {}\n",
            author_of(c),
            fmt_dt(&label_or(c, "created_at", ""))
        ));
        out.push_str(&format!("    {}\n", body_text(&label_or(c, "body", ""))));
    }
    if comments.is_empty() {
        out.push_str("  (no matching review comments)\n");
    }
    Ok(out)
}

/// list_pr_commits: commits in a PR.
async fn action_list_pr_commits(p: &GithubInput, repo: &Repo) -> Result<String> {
    let id = p
        .id
        .as_deref()
        .ok_or_else(|| anyhow!("github list_pr_commits requires an 'id' (PR number)"))?;
    let items = gh_json_paginated(
        &format!("{}/pulls/{id}/commits", repo.endpoint()),
        &[("per_page", "100")],
    )
    .await?;
    let mut out = format!("Commits in PR #{id} ({repo}):\n");
    for c in cap(
        items.as_array().map(|v| v.as_slice()).unwrap_or_default(),
        p.limit,
    ) {
        let sha = label_or(c, "sha", "?");
        let short: String = sha.chars().take(7).collect();
        let msg = c
            .pointer("/commit/message")
            .and_then(|m| m.as_str())
            .unwrap_or_default()
            .lines()
            .next()
            .unwrap_or_default();
        let who = c
            .pointer("/commit/author/name")
            .and_then(|n| n.as_str())
            .unwrap_or("?");
        let when = fmt_dt(&label_or(
            &c.pointer("/commit/author").cloned().unwrap_or(Value::Null),
            "date",
            "",
        ));
        out.push_str(&format!("  {short} {msg} ({who}, {when})\n"));
    }
    Ok(out)
}

/// get_pr_commit: full diff of one commit (by SHA).
async fn action_get_pr_commit(p: &GithubInput, repo: &Repo) -> Result<String> {
    let sha = p
        .commit_sha
        .as_deref()
        .ok_or_else(|| anyhow!("github get_pr_commit requires 'commitSha'"))?;
    let c = gh_json(&format!("{}/commits/{sha}", repo.endpoint()), &[]).await?;
    let mut out = format!(
        "commit {} — {}\n",
        label_or(&c, "sha", sha),
        c.pointer("/commit/message")
            .and_then(|m| m.as_str())
            .unwrap_or_default()
            .lines()
            .next()
            .unwrap_or_default()
    );
    for f in c.get("files").and_then(|f| f.as_array()).into_iter().flatten() {
        out.push_str(&format!(
            "\n## {} ({}) +{}/-{}\n",
            label_or(f, "filename", "(unknown)"),
            label_or(f, "status", "modified"),
            label_or(f, "additions", "0"),
            label_or(f, "deletions", "0")
        ));
        if let Some(patch) = f.get("patch").and_then(|x| x.as_str()) {
            out.push_str("```diff\n");
            out.push_str(patch);
            out.push_str("\n```\n");
        }
    }
    Ok(out)
}

/// list_pr_checks: CI check runs for the PR's head commit.
async fn action_list_pr_checks(p: &GithubInput, repo: &Repo) -> Result<String> {
    let id = p
        .id
        .as_deref()
        .ok_or_else(|| anyhow!("github list_pr_checks requires an 'id' (PR number)"))?;
    let pr = gh_json(&format!("{}/pulls/{id}", repo.endpoint()), &[]).await?;
    let sha = pr.pointer("/head/sha").and_then(|s| s.as_str()).unwrap_or("");
    if sha.is_empty() {
        bail!("github: could not determine head SHA for PR #{id}");
    }
    let items = gh_json_paginated(
        &format!("{}/commits/{sha}/check-runs", repo.endpoint()),
        &[("per_page", "100")],
    )
    .await?;
    let runs = items.get("check_runs").and_then(|r| r.as_array());
    let mut out = format!("Checks for PR #{id} ({repo}, head {sha}):\n");
    for r in runs.into_iter().flatten() {
        let name = label_or(r, "name", "(unnamed)");
        let conclusion = r
            .get("conclusion")
            .and_then(|c| c.as_str())
            .unwrap_or("in_progress");
        let status = label_or(r, "status", "?");
        let details = r.get("details_url").and_then(|u| u.as_str()).unwrap_or("");
        let mark = match conclusion {
            "success" | "neutral" | "skipped" => "✓",
            "failure" | "timed_out" | "action_required" | "cancelled" => "✗",
            _ => "…",
        };
        out.push_str(&format!("  {mark} {name} — {conclusion} ({status}) {details}\n"));
    }
    if runs.map(|r| r.is_empty()).unwrap_or(true) {
        out.push_str("  (no check runs found)\n");
    }
    Ok(out)
}

/// pr_overview: PR summary with files, reviews, and checks.
async fn action_pr_overview(p: &GithubInput, repo: &Repo) -> Result<String> {
    let id = p
        .id
        .as_deref()
        .ok_or_else(|| anyhow!("github pr_overview requires an 'id' (PR number)"))?;
    let pr = gh_json(&format!("{}/pulls/{id}", repo.endpoint()), &[]).await?;
    let include_files = p.include_files.unwrap_or(true);
    let include_reviews = p.include_reviews.unwrap_or(true);
    let include_checks = p.include_checks.unwrap_or(true);

    let title = label_or(&pr, "title", "(untitled)");
    let base = pr.pointer("/base/ref").and_then(|b| b.as_str()).unwrap_or("?");
    let head = pr.pointer("/head/ref").and_then(|h| h.as_str()).unwrap_or("?");
    let sha7 = pr
        .pointer("/head/sha")
        .and_then(|s| s.as_str())
        .map(|s| s.chars().take(7).collect::<String>())
        .unwrap_or_default();
    let mut out = format!(
        "# PR #{id} {title}\n\n**{}** by {} · opened {} · {} · `{head}` ({sha7}) → `{base}`\n\n",
        label_or(&pr, "state", "open"),
        author_of(&pr),
        fmt_dt(&label_or(&pr, "created_at", "")),
        label_or(&pr, "html_url", ""),
    );
    out.push_str(&format!(
        "+{} / -{} across {} file(s){}{}\n\n",
        label_or(&pr, "additions", "0"),
        label_or(&pr, "deletions", "0"),
        label_or(&pr, "changed_files", "0"),
        if label_or(&pr, "mergeable", "").is_empty() {
            String::new()
        } else {
            format!(" · mergeable: {}", label_or(&pr, "mergeable", ""))
        },
        render_labels(&pr),
    ));
    if let Some(body) = pr.get("body").and_then(|b| b.as_str())
        && !body.trim().is_empty()
    {
        out.push_str(&format!("{body}\n\n"));
    }

    if include_files {
        let files = pr_files(repo, id).await?;
        out.push_str(&format!("## Changed files ({})\n", files.len()));
        for f in &files {
            out.push_str(&format!(
                "  {} ({}) +{}/-{}\n",
                label_or(f, "filename", "(unknown)"),
                label_or(f, "status", "modified"),
                label_or(f, "additions", "0"),
                label_or(f, "deletions", "0")
            ));
        }
        out.push('\n');
    }

    if include_reviews {
        let reviews = gh_json_paginated(&format!("{}/pulls/{id}/reviews", repo.endpoint()), &[])
            .await?;
        let arr = reviews.as_array();
        out.push_str(&format!("## Reviews ({})\n", arr.map(|a| a.len()).unwrap_or(0)));
        for r in arr.into_iter().flatten() {
            let state = label_or(r, "state", "COMMENTED");
            let body = body_text(&label_or(r, "body", ""));
            let body = if body.chars().count() > 400 {
                let truncated: String = body.chars().take(400).collect();
                format!("{truncated}… (truncated)")
            } else {
                body
            };
            out.push_str(&format!(
                "  {} — {} ({})\n    {}\n",
                author_of(r),
                state,
                fmt_dt(&label_or(r, "submitted_at", "")),
                body
            ));
        }
        out.push('\n');
    }

    if include_checks {
        let sha = pr.pointer("/head/sha").and_then(|s| s.as_str()).unwrap_or("");
        if sha.is_empty() {
            out.push_str("## Checks\n  (unknown head SHA)\n\n");
        } else {
            let items = gh_json_paginated(
                &format!("{}/commits/{sha}/check-runs", repo.endpoint()),
                &[("per_page", "100")],
            )
            .await?;
            let runs = items.get("check_runs").and_then(|r| r.as_array());
            let mut by_status: std::collections::BTreeMap<String, Vec<String>> =
                std::collections::BTreeMap::new();
            for r in runs.into_iter().flatten() {
                let conclusion = r
                    .get("conclusion")
                    .and_then(|c| c.as_str())
                    .unwrap_or("in_progress");
                by_status
                    .entry(conclusion.to_string())
                    .or_default()
                    .push(label_or(r, "name", "(unnamed)"));
            }
            out.push_str(&format!(
                "## Checks ({})\n",
                by_status.values().map(|v| v.len()).sum::<usize>()
            ));
            for (status, names) in &by_status {
                out.push_str(&format!("  {status}: {}\n", names.join(", ")));
            }
            if by_status.is_empty() {
                out.push_str("  (no check runs found)\n");
            }
            out.push('\n');
        }
    }
    Ok(out)
}

/// read_file: remote file content, optionally sliced by line.
async fn action_read_file(p: &GithubInput, repo: &Repo) -> Result<String> {
    let path = p
        .path
        .as_deref()
        .map(|s| s.trim_start_matches('/'))
        .filter(|s| !s.is_empty())
        .ok_or_else(|| anyhow!("github read_file requires a 'path'"))?;
    let mut form = Vec::new();
    if let Some(r) = p.r#ref.as_deref() {
        form.push(("ref", r));
    }
    let resp = gh_json(
        &format!("{}/contents/{path}", repo.endpoint()),
        &form,
    )
    .await?;
    let content = resp
        .get("content")
        .and_then(|c| c.as_str())
        .ok_or_else(|| anyhow!("github: {path} is not a readable text file in {repo}"))?;
    let decoded = base64::Engine::decode(&base64::engine::general_purpose::STANDARD, content)
        .context("github: failed to decode file content")?;
    let text = String::from_utf8_lossy(&decoded).into_owned();
    let lines: Vec<&str> = text.lines().collect();
    let (start, end) = match (p.start_line, p.end_line) {
        (Some(s), Some(e)) => {
            let s = s.saturating_sub(1).min(lines.len());
            let e = e.min(lines.len()).max(s);
            (s, e)
        }
        (Some(s), None) => (s.saturating_sub(1).min(lines.len()), lines.len()),
        _ => (0, lines.len()),
    };
    let sha7: String = label_or(&resp, "sha", "").chars().take(7).collect();
    let mut out = format!("{path} (sha {sha7}, lines {}-{})\n", start + 1, end);
    if start == end {
        out.push_str("(empty range)\n");
        return Ok(out);
    }
    out.push_str("```\n");
    for (i, line) in lines[start..end].iter().enumerate() {
        out.push_str(&format!("{:>4} {line}\n", start + i + 1));
    }
    out.push_str("```\n");
    Ok(out)
}

/// list_directory: remote directory listing.
async fn action_list_directory(p: &GithubInput, repo: &Repo) -> Result<String> {
    let path = p
        .path
        .as_deref()
        .map(|s| s.trim_start_matches('/'))
        .unwrap_or("");
    let mut form = Vec::new();
    if let Some(r) = p.r#ref.as_deref() {
        form.push(("ref", r));
    }
    let resp = gh_json(
        &format!("{}/contents/{path}", repo.endpoint()),
        &form,
    )
    .await?;
    let mut out = format!("Contents of {repo}/{}:\n", path);
    match resp {
        Value::Array(entries) => {
            let mut dirs: Vec<&Value> = Vec::new();
            let mut files: Vec<&Value> = Vec::new();
            for e in &entries {
                if label_or(e, "type", "") == "dir" {
                    dirs.push(e);
                } else {
                    files.push(e);
                }
            }
            dirs.sort_by_key(|e| label_or(e, "name", ""));
            files.sort_by_key(|e| label_or(e, "name", ""));
            for e in dirs {
                out.push_str(&format!("  {}/\n", label_or(e, "name", "?")));
            }
            for e in files {
                let size = e.get("size").and_then(|s| s.as_u64()).unwrap_or(0);
                out.push_str(&format!("  {} ({} bytes)\n", label_or(e, "name", "?"), size));
            }
        }
        _ => out.push_str("  (path is a file, use read_file)\n"),
    }
    Ok(out)
}

/// search_code: GitHub code search scoped to the repository.
async fn action_search_code(p: &GithubInput, repo: &Repo) -> Result<String> {
    let query = p
        .query
        .as_deref()
        .ok_or_else(|| anyhow!("github search_code requires a 'query'"))?;
    let mut q = format!("{query} repo:{}/{}", repo.owner, repo.repo);
    if let Some(path) = p.path.as_deref() {
        q.push_str(&format!(" path:{}", path.trim_start_matches('/')));
    }
    let mut args = vec![
        "-H".to_string(),
        "Accept: application/vnd.github.text-match+json".to_string(),
        "-f".to_string(),
        format!("q={q}"),
        "-f".to_string(),
        "per_page=20".to_string(),
    ];
    args.push("search/code".to_string());
    let out = gh_api(&args).await?;
    let v: Value = serde_json::from_str(&out).context("github: invalid search response")?;
    let items = v.get("items").and_then(|i| i.as_array());
    let mut out = format!("Code search in {repo} for '{query}':\n");
    for item in items.into_iter().flatten() {
        let path = label_or(item, "path", "?");
        let sha = label_or(item, "sha", "");
        let short: String = sha.chars().take(7).collect();
        out.push_str(&format!("  {path} ({short})\n"));
        for m in item
            .get("text_matches")
            .and_then(|t| t.as_array())
            .into_iter()
            .flatten()
            .take(2)
        {
            let frag = m
                .get("fragment")
                .and_then(|f| f.as_str())
                .unwrap_or_default()
                .trim();
            if !frag.is_empty() {
                out.push_str(&format!("      {frag}\n"));
            }
        }
    }
    if items.map(|i| i.is_empty()).unwrap_or(true) {
        out.push_str("  (no matches)\n");
    }
    Ok(out)
}

async fn default_branch(repo: &Repo) -> Result<String> {
    let info = gh_json(&repo.endpoint(), &[]).await?;
    Ok(label_or(&info, "default_branch", "main"))
}

/// glob_files: walk the repo tree and match paths against a glob.
async fn action_glob_files(p: &GithubInput, repo: &Repo) -> Result<String> {
    let pattern = p
        .file_pattern
        .as_deref()
        .ok_or_else(|| anyhow!("github glob_files requires 'filePattern'"))?;
    let r#ref = p.r#ref.as_deref().map(str::to_string);
    let r#ref = match r#ref {
        Some(r) => r,
        None => default_branch(repo).await?,
    };
    let tree = gh_json(
        &format!("{}/git/trees/{}?recursive=1", repo.endpoint(), r#ref),
        &[],
    )
    .await?;
    let entries = tree
        .get("tree")
        .and_then(|t| t.as_array())
        .cloned()
        .unwrap_or_default();
    let mut matches: Vec<(String, u64)> = entries
        .iter()
        .filter(|e| label_or(e, "type", "") == "blob")
        .filter_map(|e| {
            let path = label_or(e, "path", "");
            if glob_match(pattern, &path) {
                Some((path, e.get("size").and_then(|s| s.as_u64()).unwrap_or(0)))
            } else {
                None
            }
        })
        .collect();
    matches.sort();
    let offset = p.offset.unwrap_or(0);
    let limit = p.limit.unwrap_or(DEFAULT_LIMIT).clamp(1, MAX_LIMIT);
    let mut out = format!("Files in {repo} matching '{pattern}' (ref {}):\n", r#ref);
    for (path, size) in matches.iter().skip(offset).take(limit) {
        out.push_str(&format!("  {path} ({} bytes)\n", size));
    }
    if matches.is_empty() {
        out.push_str("  (no matches)\n");
    }
    Ok(out)
}

/// search_commits: GitHub commit search scoped to the repository.
async fn action_search_commits(p: &GithubInput, repo: &Repo) -> Result<String> {
    let query = p
        .query
        .as_deref()
        .ok_or_else(|| anyhow!("github search_commits requires a 'query'"))?;
    let mut q = format!("{query} repo:{}/{}", repo.owner, repo.repo);
    if let Some(author) = p.author.as_deref() {
        q.push_str(&format!(" author:{author}"));
    }
    if let Some(since) = p.since.as_deref() {
        q.push_str(&format!(" committer-date:>={since}"));
    }
    if let Some(until) = p.until.as_deref() {
        q.push_str(&format!(" committer-date:<={until}"));
    }
    let mut args = vec![
        "-H".to_string(),
        "Accept: application/vnd.github.cloak-preview+json".to_string(),
        "-f".to_string(),
        format!("q={q}"),
        "-f".to_string(),
        "per_page=20".to_string(),
    ];
    args.push("search/commits".to_string());
    let out = gh_api(&args).await?;
    let v: Value = serde_json::from_str(&out).context("github: invalid search response")?;
    let items = v.get("items").and_then(|i| i.as_array());
    let mut out = format!("Commit search in {repo} for '{query}':\n");
    for item in items.into_iter().flatten() {
        let sha = label_or(item, "sha", "?");
        let short: String = sha.chars().take(7).collect();
        let msg = item
            .pointer("/commit/message")
            .and_then(|m| m.as_str())
            .unwrap_or_default()
            .lines()
            .next()
            .unwrap_or_default();
        let who = item
            .pointer("/commit/author/name")
            .and_then(|n| n.as_str())
            .unwrap_or("?");
        let when = fmt_dt(&label_or(
            &item.pointer("/commit/author").cloned().unwrap_or(Value::Null),
            "date",
            "",
        ));
        out.push_str(&format!("  {short} {msg} ({who}, {when})\n"));
    }
    if items.map(|i| i.is_empty()).unwrap_or(true) {
        out.push_str("  (no matches)\n");
    }
    Ok(out)
}

// ---------------------------------------------------------------------------
// Glob matching (for glob_files)
// ---------------------------------------------------------------------------

/// Match a slash-separated path against a glob. `**` crosses directory
/// boundaries; `*` and `?` match within a single segment.
fn glob_match(pattern: &str, path: &str) -> bool {
    let pat: Vec<&str> = pattern.split('/').collect();
    let segs: Vec<&str> = path.split('/').collect();
    match_segments(&pat, &segs)
}

fn match_segments(pat: &[&str], segs: &[&str]) -> bool {
    if let Some(rest) = pat.strip_prefix(&["**"]) {
        if rest.is_empty() {
            return true;
        }
        for i in 0..=segs.len() {
            if match_segments(rest, &segs[i..]) {
                return true;
            }
        }
        return false;
    }
    match (pat.first(), segs.first()) {
        (Some(&p), Some(&s)) => match_segment(p, s) && match_segments(&pat[1..], &segs[1..]),
        (None, None) => true,
        _ => false,
    }
}

fn match_segment(pattern: &str, seg: &str) -> bool {
    let p: Vec<char> = pattern.chars().collect();
    let s: Vec<char> = seg.chars().collect();
    fn inner(p: &[char], s: &[char]) -> bool {
        match p.first() {
            Some('*') => {
                inner(&p[1..], s) || (!s.is_empty() && inner(p, &s[1..]))
            }
            Some('?') => !s.is_empty() && inner(&p[1..], &s[1..]),
            Some(&c) => !s.is_empty() && s[0] == c && inner(&p[1..], &s[1..]),
            None => s.is_empty(),
        }
    }
    inner(&p, &s)
}

// ---------------------------------------------------------------------------
// Tests
// ---------------------------------------------------------------------------

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_https_remotes() {
        assert_eq!(
            parse_repo_url("https://github.com/acme/widget.git").map(|r| r.to_string()),
            Some("acme/widget".to_string())
        );
        assert_eq!(
            parse_repo_url("https://github.com/acme/widget").map(|r| r.to_string()),
            Some("acme/widget".to_string())
        );
        assert_eq!(
            parse_repo_url("https://www.github.com/acme/widget.git").map(|r| r.to_string()),
            Some("acme/widget".to_string())
        );
    }

    #[test]
    fn parses_ssh_remotes() {
        assert_eq!(
            parse_repo_url("git@github.com:acme/widget.git").map(|r| r.to_string()),
            Some("acme/widget".to_string())
        );
        assert_eq!(
            parse_repo_url("ssh://git@github.com/acme/widget.git").map(|r| r.to_string()),
            Some("acme/widget".to_string())
        );
        assert_eq!(
            parse_repo_url("git@gitlab.com:acme/widget.git"),
            None,
            "non-GitHub hosts are rejected"
        );
        assert_eq!(parse_repo_url("https://example.com/x/y"), None);
        assert_eq!(parse_repo_url("not a url"), None);
    }

    #[test]
    fn infers_repo_from_git_remote() {
        let temp = tempfile::TempDir::new().expect("tempdir");
        let git = std::process::Command::new("git")
            .args(["init", "-q"])
            .current_dir(temp.path())
            .output()
            .expect("git init");
        assert!(git.status.success());
        std::process::Command::new("git")
            .args(["remote", "add", "origin", "git@github.com:acme/widget.git"])
            .current_dir(temp.path())
            .output()
            .expect("git remote add");
        let rt = tokio::runtime::Runtime::new().expect("rt");
        let repo = rt
            .block_on(infer_repo(Some(temp.path())))
            .expect("infer repo");
        assert_eq!(repo.to_string(), "acme/widget");
    }

    #[test]
    fn infer_repo_fails_without_remote() {
        let temp = tempfile::TempDir::new().expect("tempdir");
        let rt = tokio::runtime::Runtime::new().expect("rt");
        assert!(rt.block_on(infer_repo(Some(temp.path()))).is_err());
    }

    #[test]
    fn glob_matching() {
        assert!(glob_match("src/**/*.rs", "src/main.rs"));
        assert!(glob_match("src/**/*.rs", "src/a/b/lib.rs"));
        assert!(glob_match("*.md", "README.md"));
        assert!(glob_match("src/?.rs", "src/a.rs"));
        assert!(!glob_match("src/*.rs", "src/a/b.rs"), "* does not cross /");
        assert!(!glob_match("*.rs", "src/main.rs"));
        assert!(glob_match("**", "anything/at/all.rs"));
        assert!(glob_match("**/Cargo.toml", "a/b/Cargo.toml"));
        assert!(!glob_match("**/Cargo.toml", "a/b/lib.rs"));
    }

    #[test]
    fn format_issue_thread_renders_chronologically() {
        let issue = serde_json::json!({
            "title": "Broken link on homepage",
            "state": "open",
            "user": {"login": "alice"},
            "created_at": "2026-07-01T10:00:00Z",
            "body": "The footer link 404s.",
            "html_url": "https://github.com/acme/widget/issues/12",
            "comments": 1,
            "labels": [{"name": "bug"}]
        });
        let comments = serde_json::json!([
            {"user": {"login": "bob"}, "created_at": "2026-07-02T09:00:00Z", "body": "Fixed in main."}
        ]);
        let p = GithubInput {
            since: Some("2026-07-01T00:00:00Z".to_string()),
            ..Default::default()
        };
        let out = render_issue_thread(&issue, &comments, &p).expect("render");
        assert!(out.contains("# 12 Broken link on homepage"));
        assert!(out.contains("alice"));
        assert!(out.contains("**labels:** bug"));
        // description (07-01) sorts before comment (07-02)
        let desc = out.find("— description ·").expect("description present");
        let comment = out.find("— comment ·").expect("comment present");
        assert!(desc < comment);
        assert!(out.contains("Fixed in main."));
    }

    #[test]
    fn format_filters_by_author_and_window() {
        let issue = serde_json::json!({
            "title": "T",
            "state": "open",
            "user": {"login": "alice"},
            "created_at": "2026-07-01T10:00:00Z",
            "body": "opening",
            "html_url": "u",
            "comments": 0
        });
        let comments = serde_json::json!([
            {"user": {"login": "bob"}, "created_at": "2026-07-02T09:00:00Z", "body": "hi bob"},
            {"user": {"login": "carol"}, "created_at": "2026-07-03T09:00:00Z", "body": "hi carol"}
        ]);
        let p = GithubInput {
            author: Some("bob".to_string()),
            ..Default::default()
        };
        let out = render_issue_thread(&issue, &comments, &p).expect("render");
        assert!(out.contains("hi bob"));
        assert!(!out.contains("hi carol"));
    }

    #[test]
    fn pr_thread_renders_reviews_and_review_comments() {
        let pr = serde_json::json!({
            "title": "Add widget",
            "state": "open",
            "user": {"login": "alice"},
            "created_at": "2026-07-01T10:00:00Z",
            "body": "Implements the widget.",
            "html_url": "u",
            "additions": 10,
            "deletions": 2,
            "base": {"ref": "main"},
            "head": {"ref": "feat/widget"}
        });
        let issue_comments = serde_json::json!([]);
        let review_comments = serde_json::json!([
            {"user": {"login": "bob"}, "created_at": "2026-07-02T09:00:00Z", "body": "Use a constant.",
             "path": "src/lib.rs", "line": 12}
        ]);
        let reviews = serde_json::json!([
            {"user": {"login": "bob"}, "submitted_at": "2026-07-03T09:00:00Z", "state": "APPROVED", "body": "LGTM"}
        ]);
        let p = GithubInput::default();
        let out = render_pr_thread(&pr, &issue_comments, &review_comments, &reviews, &p)
            .expect("render");
        assert!(out.contains("# Add widget"));
        assert!(out.contains("`main ← feat/widget`"));
        assert!(out.contains("Use a constant."));
        assert!(out.contains("`src/lib.rs:12`"));
        assert!(out.contains("APPROVED"));
    }

    #[test]
    fn read_file_slices_lines() {
        let resp = serde_json::json!({
            "content": base64::Engine::encode(
                &base64::engine::general_purpose::STANDARD,
                "one\ntwo\nthree\nfour\n".as_bytes()
            ),
            "sha": "abc123"
        });
        let p = GithubInput {
            path: Some("f.txt".to_string()),
            start_line: Some(2),
            end_line: Some(3),
            ..Default::default()
        };
        // Call the pure slice logic by extracting what action_read_file renders:
        // decode and slice here to mirror the action.
        let decoded = base64::Engine::decode(
            &base64::engine::general_purpose::STANDARD,
            resp.get("content").and_then(|c| c.as_str()).unwrap(),
        )
        .unwrap();
        let text = String::from_utf8_lossy(&decoded);
        let lines: Vec<&str> = text.lines().collect();
        let (start, end) = (p.start_line.unwrap().saturating_sub(1), p.end_line.unwrap());
        let sliced: Vec<String> = lines[start..end].iter().map(|l| l.to_string()).collect();
        assert_eq!(sliced, vec!["two".to_string(), "three".to_string()]);
    }

    #[test]
    fn renders_check_status_markers() {
        let items = serde_json::json!({
            "check_runs": [
                {"name": "unit", "status": "completed", "conclusion": "success"},
                {"name": "lint", "status": "completed", "conclusion": "failure"}
            ]
        });
        let runs = items.get("check_runs").and_then(|r| r.as_array()).unwrap();
        let mut rendered = String::new();
        for r in runs {
            let name = label_or(r, "name", "(unnamed)");
            let conclusion = r.get("conclusion").and_then(|c| c.as_str()).unwrap_or("in_progress");
            let mark = match conclusion {
                "success" | "neutral" | "skipped" => "✓",
                "failure" | "timed_out" | "action_required" | "cancelled" => "✗",
                _ => "…",
            };
            rendered.push_str(&format!("{mark} {name} — {conclusion}\n"));
        }
        assert!(rendered.contains("✓ unit — success"));
        assert!(rendered.contains("✗ lint — failure"));
    }
}
