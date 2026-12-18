//! gh-backed `git.*` WS-RPC methods: pull-request resolution/snapshot,
//! detached worktrees and `preparePullRequestThread`. Mirrors
//! `packages/contracts/src/git.ts` wire shapes; semantics follow
//! `GitManager`/`GitCore`/`GitHubCli` in the upstream server.

use serde_json::{Value, json};
use std::path::{Path, PathBuf};
use std::process::Command;

use crate::git_domain::{cwd_of, err, ok, require_repo, run, stdout, str_arg};
use crate::github_inbox::{gh_json, gh_run, graphql_host, summarize_error};
use crate::todo::WsErr;

const PR_SUMMARY_FIELDS: &str = "number,title,url,baseRefName,headRefName,state,mergedAt,isDraft,mergeable,additions,deletions,changedFiles,isCrossRepository,headRepository,headRepositoryOwner,updatedAt";
const PR_SNAPSHOT_FIELDS: &str = "number,title,url,baseRefName,headRefName,state,mergedAt,isDraft,mergeable,additions,deletions,changedFiles,isCrossRepository,headRepository,headRepositoryOwner,updatedAt,headRefOid,statusCheckRollup";

const REVIEW_THREADS_QUERY: &str =
    "query($owner: String!, $repo: String!, $number: Int!, $first: Int!, $after: String) {
  repository(owner: $owner, name: $repo) {
    pullRequest(number: $number) {
      reviewThreads(first: $first, after: $after) {
        nodes {
          isResolved
          comments(first: 1) {
            nodes {
              id
              body
              path
              url
              createdAt
              author { login }
            }
          }
        }
        pageInfo {
          hasNextPage
          endCursor
        }
      }
    }
  }
}";

const REVIEW_THREAD_PAGE_SIZE: usize = 50;
const REVIEW_THREAD_PAGE_LIMIT: usize = 5;
const REVIEW_COMMENT_LIMIT: usize = 20;

pub fn handles(tag: &str) -> bool {
    matches!(
        tag,
        "git.resolvePullRequest"
            | "git.pullRequestSnapshot"
            | "git.preparePullRequestThread"
            | "git.runStackedAction"
            | "git.cancelGeneration"
    )
}

/// `Ok(None)` = `Schema.Void` success.
pub fn handle(tag: &str, payload: &Value) -> Result<Option<Value>, WsErr> {
    match tag {
        "git.resolvePullRequest" => resolve_pull_request(&cwd_of(payload)?, payload).map(Some),
        "git.pullRequestSnapshot" => pull_request_snapshot(&cwd_of(payload)?, payload).map(Some),
        "git.preparePullRequestThread" => {
            prepare_pull_request_thread(&cwd_of(payload)?, payload).map(Some)
        }
        "git.cancelGeneration" => {
            let cancelled = crate::git_action_registry::cancel_generation(
                str_arg(payload, "actionId")?, str_arg(payload, "generationId")?,
            );
            Ok(Some(json!({"cancelled":cancelled})))
        }
        "git.runStackedAction" => run_stacked_action(&cwd_of(payload)?, payload).map(Some),

        _ => Err(err(format!("unhandled git tag {tag}"))),
    }
}

// ---------------------------------------------------------------------------------------------
// small helpers
// ---------------------------------------------------------------------------------------------

fn gh_err(e: String) -> WsErr {
    err(e)
}

fn normalize_pr_reference(reference: &str) -> String {
    let trimmed = reference.trim();
    if let Some(rest) = trimmed.strip_prefix('#') {
        if !rest.is_empty() && rest.chars().all(|c| c.is_ascii_digit()) {
            return rest.to_string();
        }
    }
    trimmed.to_string()
}

fn canonicalize(path: &str) -> String {
    std::fs::canonicalize(path)
        .map(|p| p.to_string_lossy().to_string())
        .unwrap_or_else(|_| path.to_string())
}

fn opt_str(v: &Value) -> Option<String> {
    v.as_str()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(String::from)
}

fn diff_count(v: &Value) -> Value {
    v.as_i64()
        .filter(|n| *n >= 0)
        .map(|n| json!(n))
        .unwrap_or(Value::Null)
}

/// `toResolvedPullRequest` + the head-remote fields the worktree flow needs.
fn normalize_pr_summary(raw: &Value) -> (Value, HeadRemoteInfo) {
    let merged_at = opt_str(&raw["mergedAt"]).unwrap_or_default();
    let state_raw = raw["state"].as_str().unwrap_or("");
    let state = if !merged_at.is_empty() || state_raw == "MERGED" {
        "merged"
    } else if state_raw == "CLOSED" {
        "closed"
    } else {
        "open"
    };
    let mergeability = match raw["mergeable"].as_str() {
        Some("MERGEABLE") => "mergeable",
        Some("CONFLICTING") => "conflicting",
        _ => "unknown",
    };
    let head_nwo = raw["headRepository"]["nameWithOwner"]
        .as_str()
        .map(String::from);
    let head_owner = opt_str(&raw["headRepositoryOwner"]["login"]).or_else(|| {
        head_nwo
            .as_deref()
            .and_then(|n| n.split('/').next())
            .map(String::from)
    });
    let pr = json!({
        "number": raw["number"],
        "title": raw["title"],
        "url": raw["url"],
        "baseBranch": raw["baseRefName"],
        "headBranch": raw["headRefName"],
        "state": state,
        "isDraft": raw["isDraft"].as_bool().unwrap_or(false),
        "mergeability": mergeability,
        "additions": diff_count(&raw["additions"]),
        "deletions": diff_count(&raw["deletions"]),
        "changedFiles": diff_count(&raw["changedFiles"]),
    });
    let info = HeadRemoteInfo {
        is_cross_repository: raw["isCrossRepository"].as_bool(),
        head_repo_nwo: head_nwo,
        head_owner_login: head_owner,
    };
    (pr, info)
}

struct HeadRemoteInfo {
    is_cross_repository: Option<bool>,
    head_repo_nwo: Option<String>,
    head_owner_login: Option<String>,
}

/// `parsePullRequestRepositoryFromUrl`: host + owner + repo from a PR web URL.
fn parse_pr_repo_from_url(url: &str) -> Option<(String, String, String)> {
    let rest = url
        .trim()
        .strip_prefix("https://")
        .or_else(|| url.trim().strip_prefix("http://"))?;
    let mut parts = rest.split('/');
    let host = parts.next()?.to_string();
    let owner = parts.next()?.to_string();
    let repo = parts.next()?.to_string();
    let kind = parts.next()?;
    if kind != "pull" || host.is_empty() || owner.is_empty() || repo.is_empty() {
        return None;
    }
    Some((host, owner, repo))
}

/// `resolveHeadRepositoryNameWithOwner`: explicit headRepository.nameWithOwner,
/// else owner/repo rebuilt from the PR url for cross-repo heads.
fn head_repo_nwo(pr: &Value, info: &HeadRemoteInfo) -> Option<String> {
    if let Some(nwo) = &info.head_repo_nwo {
        let n = nwo.trim();
        if !n.is_empty() {
            return Some(n.to_string());
        }
    }
    if info.is_cross_repository != Some(true) {
        return None;
    }
    let owner = info.head_owner_login.as_deref()?.trim();
    if owner.is_empty() {
        return None;
    }
    let (_host, _o, repo) = parse_pr_repo_from_url(pr["url"].as_str()?)?;
    Some(format!("{owner}/{repo}"))
}

/// `resolvePullRequestWorktreeLocalBranchName`.
fn local_pr_branch(pr: &Value, info: &HeadRemoteInfo) -> String {
    let head = pr["headBranch"].as_str().unwrap_or("").to_string();
    if info.is_cross_repository != Some(true) {
        return head;
    }
    let sanitized = sanitize_branch_fragment(&head);
    let suffix = if sanitized.is_empty() {
        "head"
    } else {
        sanitized.as_str()
    };
    format!("synara/pr-{}/{suffix}", pr["number"].as_i64().unwrap_or(0))
}

/// Port of `sanitizeBranchFragment` (packages/shared/src/git.ts).
fn sanitize_branch_fragment(raw: &str) -> String {
    let normalized: String = raw
        .trim()
        .to_lowercase()
        .chars()
        .filter(|c| *c != '\'' && *c != '"' && *c != '`')
        .collect();
    let normalized = normalized.trim_matches(|c: char| "./\t _-".contains(c));
    let mut out = String::with_capacity(normalized.len());
    let mut last_dash = false;
    for c in normalized.chars() {
        if c.is_ascii_alphanumeric() || matches!(c, '/' | '_' | '-') {
            out.push(c);
            last_dash = false;
        } else if !last_dash {
            out.push('-');
            last_dash = true;
        }
    }
    // collapse runs of '-' and '/'
    let collapsed = out
        .split('/')
        .filter(|s| !s.is_empty())
        .collect::<Vec<_>>()
        .join("/");
    let trimmed = collapsed.trim_matches(|c: char| "./_-".contains(c));
    let sliced: String = trimmed.chars().take(64).collect();
    let sliced = sliced
        .trim_end_matches(|c: char| "./_-".contains(c))
        .to_string();
    if sliced.is_empty() {
        "update".to_string()
    } else {
        sliced
    }
}

fn sanitize_remote_name(raw: &str) -> String {
    let s: String = raw
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || matches!(c, '-' | '_' | '.') {
                c
            } else {
                '-'
            }
        })
        .collect();
    let s = s.trim_matches('-');
    if s.is_empty() {
        "fork".to_string()
    } else {
        s.to_string()
    }
}

fn gh_pr_view(cwd: &str, reference: &str, fields: &str) -> Result<Value, WsErr> {
    let args: Vec<String> = vec![
        "pr".into(),
        "view".into(),
        reference.into(),
        "--json".into(),
        fields.into(),
    ];
    gh_json(&args, cwd).map_err(gh_err)
}

// ---------------------------------------------------------------------------------------------
// git.resolvePullRequest
// ---------------------------------------------------------------------------------------------

fn resolve_pull_request(cwd: &str, payload: &Value) -> Result<Value, WsErr> {
    let reference = normalize_pr_reference(str_arg(payload, "reference")?);
    let args: Vec<String> = vec![
        "pr".into(),
        "view".into(),
        reference,
        "--json".into(),
        PR_SUMMARY_FIELDS.into(),
    ];
    let raw = crate::github_inbox::with_github_read(|| gh_json(&args, cwd)).map_err(gh_err)?;
    let (pr, _info) = normalize_pr_summary(&raw);
    Ok(json!({ "pullRequest": pr }))
}

// ---------------------------------------------------------------------------------------------
// git.pullRequestSnapshot
// ---------------------------------------------------------------------------------------------

fn normalize_check(item: &Value) -> Option<Value> {
    let name = opt_str(&item["name"]).or_else(|| opt_str(&item["context"]))?;
    let status = match item["state"].as_str() {
        Some("SUCCESS") => "success",
        Some("FAILURE") | Some("ERROR") => "failure",
        Some(_) => "pending",
        None => match item["status"].as_str() {
            Some(s) if s != "COMPLETED" => "pending",
            _ => match item["conclusion"].as_str() {
                Some("SUCCESS") => "success",
                Some("FAILURE")
                | Some("TIMED_OUT")
                | Some("ACTION_REQUIRED")
                | Some("STARTUP_FAILURE") => "failure",
                Some("SKIPPED") => "skipped",
                Some("CANCELLED") => "cancelled",
                Some("NEUTRAL") | Some("STALE") => "neutral",
                _ => "pending",
            },
        },
    };
    let url = opt_str(&item["detailsUrl"]).or_else(|| opt_str(&item["targetUrl"]));
    Some(json!({ "name": name, "status": status, "url": url }))
}

fn review_comments(
    cwd: &str,
    host: &str,
    owner: &str,
    repo: &str,
    number: i64,
) -> Result<(Vec<Value>, bool), String> {
    let mut comments: Vec<Value> = Vec::new();
    let mut after: Option<String> = None;
    let mut truncated = false;
    let mut pages = 0;
    loop {
        pages += 1;
        let mut vars: Vec<String> = vec![
            "-F".into(),
            format!("owner={owner}"),
            "-F".into(),
            format!("repo={repo}"),
            "-F".into(),
            format!("number={number}"),
            "-F".into(),
            format!("first={REVIEW_THREAD_PAGE_SIZE}"),
        ];
        if let Some(a) = &after {
            vars.push("-F".into());
            vars.push(format!("after={a}"));
        }
        let decoded = graphql_host(host, REVIEW_THREADS_QUERY, &vars, cwd)?;
        if let Some(errors) = decoded["errors"].as_array() {
            let messages: Vec<String> = errors
                .iter()
                .filter_map(|e| e["message"].as_str().map(str::trim).map(String::from))
                .filter(|m| !m.is_empty())
                .collect();
            if !messages.is_empty() {
                return Err(format!(
                    "GitHub GraphQL returned errors: {}",
                    messages.join("; ")
                ));
            }
        }
        let threads = decoded["data"]["repository"]["pullRequest"]["reviewThreads"]["nodes"]
            .as_array()
            .cloned()
            .unwrap_or_default();
        let mut page_comments: Vec<Value> = Vec::new();
        for thread in threads {
            if thread["isResolved"].as_bool() == Some(true) {
                continue;
            }
            let Some(root) = thread["comments"]["nodes"]
                .as_array()
                .and_then(|n| n.iter().find(|c| !c.is_null()))
            else {
                continue;
            };
            page_comments.push(json!({
                "id": root["id"],
                "author": opt_str(&root["author"]["login"]),
                "body": root["body"].as_str().unwrap_or(""),
                "path": opt_str(&root["path"]),
                "url": opt_str(&root["url"]),
                "createdAt": opt_str(&root["createdAt"]),
            }));
        }
        let remaining = REVIEW_COMMENT_LIMIT.saturating_sub(comments.len());
        if page_comments.len() > remaining {
            truncated = true;
        }
        comments.extend(page_comments.into_iter().take(remaining));

        let page_info = &decoded["data"]["repository"]["pullRequest"]["reviewThreads"]["pageInfo"];
        let has_next = page_info["hasNextPage"].as_bool() == Some(true);
        let end_cursor = opt_str(&page_info["endCursor"]);
        let can_next = has_next
            && end_cursor.is_some()
            && comments.len() < REVIEW_COMMENT_LIMIT
            && pages < REVIEW_THREAD_PAGE_LIMIT;
        if !can_next && has_next {
            truncated = true;
        }
        after = can_next.then(|| end_cursor.unwrap());
        if after.is_none() {
            break;
        }
    }
    Ok((comments, truncated))
}

fn pull_request_snapshot(cwd: &str, payload: &Value) -> Result<Value, WsErr> {
    crate::github_inbox::with_github_read(|| {
        pull_request_snapshot_inner(cwd, payload).map_err(|error| error.0)
    })
    .map_err(err)
}

fn pull_request_snapshot_inner(cwd: &str, payload: &Value) -> Result<Value, WsErr> {
    let reference = normalize_pr_reference(str_arg(payload, "reference")?);
    let raw = gh_pr_view(cwd, &reference, PR_SNAPSHOT_FIELDS)?;
    let (pr, _info) = normalize_pr_summary(&raw);
    let checks: Vec<Value> = raw["statusCheckRollup"]
        .as_array()
        .map(|arr| arr.iter().filter_map(normalize_check).collect())
        .unwrap_or_default();

    let url = pr["url"].as_str().unwrap_or("");
    let (host, owner, repo) = parse_pr_repo_from_url(url).ok_or_else(|| {
        err(format!(
            "Could not determine the repository from the pull request URL: {url}"
        ))
    })?;
    let number = pr["number"].as_i64().unwrap_or(0);
    let (comments, comments_truncated, comments_error) =
        match review_comments(cwd, &host, &owner, &repo, number) {
            Ok((c, t)) => (c, t, Value::Null),
            Err(e) => (Vec::new(), false, json!(e)),
        };
    Ok(json!({
        "pullRequest": pr,
        "checks": checks,
        "comments": comments,
        "commentsTruncated": comments_truncated,
        "commentsError": comments_error,
    }))
}

// ---------------------------------------------------------------------------------------------
// git / gh plumbing for the worktree flows
// ---------------------------------------------------------------------------------------------

fn primary_remote_name(cwd: &str) -> Result<String, WsErr> {
    if ok(cwd, &["remote", "get-url", "origin"]) {
        return Ok("origin".to_string());
    }
    match list_remote_names(cwd).into_iter().next() {
        Some(remote) => Ok(remote),
        None => Err(err("No git remote is configured for this repository.")),
    }
}

fn config_value(cwd: &str, key: &str) -> Option<String> {
    stdout(cwd, &["config", "--get", key], "git")
        .ok()
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
}

fn normalize_remote_url(url: &str) -> String {
    let s = url.trim().trim_end_matches('/');
    let s = s.strip_suffix(".git").unwrap_or(s);
    s.to_lowercase()
}

fn parse_remote_fetch_urls(cwd: &str) -> Vec<(String, String)> {
    let out = stdout(cwd, &["remote", "-v"], "git").unwrap_or_default();
    let mut remotes = Vec::new();
    for line in out.lines() {
        let t = line.trim();
        let Some((name, rest)) = t.split_once(|c: char| c.is_whitespace()) else {
            continue;
        };
        let Some((url, dir)) = rest.trim().rsplit_once(' ') else {
            continue;
        };
        if dir.trim() == "(fetch)" && !name.is_empty() {
            remotes.push((name.to_string(), url.to_string()));
        }
    }
    remotes
}

/// `ensureRemote`: reuse a remote whose fetch URL already matches, else add one.
fn ensure_remote(cwd: &str, preferred: &str, url: &str) -> Result<String, WsErr> {
    let preferred = sanitize_remote_name(preferred);
    let target = normalize_remote_url(url);
    let remotes = parse_remote_fetch_urls(cwd);
    for (name, remote_url) in &remotes {
        if normalize_remote_url(remote_url) == target {
            return Ok(name.clone());
        }
    }
    let mut candidate = preferred.clone();
    let mut suffix = 1;
    while remotes.iter().any(|(n, _)| n == &candidate) {
        candidate = format!("{preferred}-{suffix}");
        suffix += 1;
    }
    run(cwd, &["remote", "add", &candidate, url]).and_then(|o| {
        if o.status.success() {
            Ok(())
        } else {
            Err(err(format!(
                "git remote add failed: {}",
                String::from_utf8_lossy(&o.stderr)
                    .trim()
                    .lines()
                    .next()
                    .unwrap_or("")
            )))
        }
    })?;
    Ok(candidate)
}

fn repo_clone_urls(cwd: &str, nwo: &str) -> Result<(String, String), WsErr> {
    let raw = gh_json(
        &[
            "repo".into(),
            "view".into(),
            nwo.into(),
            "--json".into(),
            "nameWithOwner,url,sshUrl".into(),
        ],
        cwd,
    )
    .map_err(gh_err)?;
    Ok((
        raw["url"].as_str().unwrap_or("").to_string(),
        raw["sshUrl"].as_str().unwrap_or("").to_string(),
    ))
}

fn prefers_ssh(url: &str) -> bool {
    let t = url.trim();
    t.starts_with("git@") || t.starts_with("ssh://")
}

fn set_branch_upstream(
    cwd: &str,
    local: &str,
    remote: &str,
    remote_branch: &str,
) -> Result<(), WsErr> {
    let out = git_mutation_output(
        cwd,
        &[
            "branch",
            "--set-upstream-to",
            &format!("{remote}/{remote_branch}"),
            local,
        ],
    )
    .map_err(|e| err(format!("failed to spawn git: {}", e.0)))?;
    if !out.succeeded() {
        return Err(err(format!(
            "git branch --set-upstream-to: {}",
            out.stderr.trim().lines().next().unwrap_or("git failed")
        )));
    }
    Ok(())
}

fn fetch_pr_branch(cwd: &str, pr_number: i64, branch: &str) -> Result<(), WsErr> {
    let remote = primary_remote_name(cwd)?;
    let refspec = format!("+refs/pull/{pr_number}/head:refs/heads/{branch}");
    let out = git_mutation_output(cwd, &["fetch", "--quiet", "--no-tags", &remote, &refspec])
        .map_err(|e| err(format!("failed to spawn git: {}", e.0)))?;
    if !out.succeeded() {
        return Err(err(format!(
            "git fetch pull request branch failed: {}",
            out.stderr.trim().lines().next().unwrap_or("")
        )));
    }
    Ok(())
}

fn fetch_remote_branch(
    cwd: &str,
    remote: &str,
    remote_branch: &str,
    local: &str,
) -> Result<(), WsErr> {
    let refspec = format!("+refs/heads/{remote_branch}:refs/remotes/{remote}/{remote_branch}");
    let out = git_mutation_output(cwd, &["fetch", "--quiet", "--no-tags", remote, &refspec])
        .map_err(|e| err(format!("failed to spawn git: {}", e.0)))?;
    if !out.succeeded() {
        return Err(err(format!(
            "git fetch remote branch failed: {}",
            out.stderr.trim().lines().next().unwrap_or("")
        )));
    }
    let target = format!("{remote}/{remote_branch}");
    let exists = ok(
        cwd,
        &["show-ref", "--verify", "-q", &format!("refs/heads/{local}")],
    );
    let args: Vec<&str> = if exists {
        vec!["branch", "--force", local, &target]
    } else {
        vec!["branch", local, &target]
    };
    let out = git_mutation_output(cwd, &args)
        .map_err(|e| err(format!("failed to spawn git: {}", e.0)))?;
    if !out.succeeded() {
        return Err(err(format!(
            "git branch failed: {}",
            out.stderr.trim().lines().next().unwrap_or("")
        )));
    }
    Ok(())
}

fn parse_nwo_from_remote_url(url: &str) -> Option<String> {
    let t = url.trim();
    let body = if let Some(rest) = t.strip_prefix("git@github.com:") {
        rest
    } else if let Some(rest) = t.strip_prefix("ssh://git@github.com/") {
        rest
    } else if let Some(rest) = t.strip_prefix("https://github.com/") {
        rest
    } else if let Some(rest) = t.strip_prefix("git://github.com/") {
        rest
    } else {
        return None;
    };
    let body = body
        .trim_end_matches('/')
        .strip_suffix(".git")
        .unwrap_or(body.trim_end_matches('/'));
    let mut parts = body.split('/');
    let owner = parts.next()?;
    let repo = parts.next()?;
    if owner.is_empty() || repo.is_empty() {
        return None;
    }
    Some(format!("{owner}/{repo}"))
}

fn remote_repo_nwo(cwd: &str, remote: Option<&str>) -> Option<String> {
    let remote = remote?;
    let url = config_value(cwd, &format!("remote.{remote}.url"))?;
    parse_nwo_from_remote_url(&url)
}

/// `configurePullRequestHeadUpstream`: best-effort, errors are logged upstream
/// (and silently swallowed — a failed upstream setup never fails the call).
fn configure_pr_head_upstream(cwd: &str, pr: &Value, info: &HeadRemoteInfo, local_branch: &str) {
    let head_branch = pr["headBranch"].as_str().unwrap_or("");
    let Some(nwo) = head_repo_nwo(pr, info) else {
        return;
    };
    let inner = (|| -> Result<(), WsErr> {
        let (https, ssh) = repo_clone_urls(cwd, &nwo)?;
        let origin_url = config_value(cwd, "remote.origin.url").unwrap_or_default();
        let remote_url = if prefers_ssh(&origin_url) { ssh } else { https };
        let preferred = info
            .head_owner_login
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(String::from)
            .or_else(|| nwo.split('/').next().map(String::from))
            .unwrap_or_else(|| "fork".to_string());
        let remote = ensure_remote(cwd, &preferred, &remote_url)?;
        set_branch_upstream(cwd, local_branch, &remote, head_branch)
    })();
    let _ = inner;
}

fn materialize_pr_head_branch(
    cwd: &str,
    pr: &Value,
    info: &HeadRemoteInfo,
    local: &str,
) -> Result<(), WsErr> {
    let head_branch = pr["headBranch"].as_str().unwrap_or("");
    let number = pr["number"].as_i64().unwrap_or(0);
    let Some(nwo) = head_repo_nwo(pr, info) else {
        return fetch_pr_branch(cwd, number, local);
    };
    let via_remote = (|| -> Result<(), WsErr> {
        let (https, ssh) = repo_clone_urls(cwd, &nwo)?;
        let origin_url = config_value(cwd, "remote.origin.url").unwrap_or_default();
        let remote_url = if prefers_ssh(&origin_url) { ssh } else { https };
        let preferred = info
            .head_owner_login
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(String::from)
            .or_else(|| nwo.split('/').next().map(String::from))
            .unwrap_or_else(|| "fork".to_string());
        let remote = ensure_remote(cwd, &preferred, &remote_url)?;
        fetch_remote_branch(cwd, &remote, head_branch, local)?;
        set_branch_upstream(cwd, local, &remote, head_branch)
    })();
    if via_remote.is_err() {
        fetch_pr_branch(cwd, number, local)
    } else {
        via_remote
    }
}

fn worktrees_dir() -> PathBuf {
    // upstream: join(baseDir, "worktrees"); state_dir() = <base>/userdata
    Path::new(&crate::todo::state_dir())
        .parent()
        .unwrap_or_else(|| Path::new("."))
        .join("worktrees")
}

/// Local branches: (name, worktree_path). Mirrors listBranches' worktree map.
fn local_branches_with_worktrees(cwd: &str) -> Vec<(String, Option<String>)> {
    let mut worktrees: Vec<(String, String)> = Vec::new();
    if let Ok(wt_out) = stdout(cwd, &["worktree", "list", "--porcelain"], "git") {
        let mut wt_path = String::new();
        for line in wt_out.lines().chain(std::iter::once("")) {
            if let Some(p) = line.strip_prefix("worktree ") {
                wt_path = p.to_string();
            } else if let Some(b) = line.strip_prefix("branch refs/heads/") {
                worktrees.push((b.to_string(), wt_path.clone()));
            } else if line.is_empty() {
                wt_path.clear();
            }
        }
    }
    let refs = stdout(
        cwd,
        &["for-each-ref", "--format=%(refname:short)", "refs/heads"],
        "git",
    )
    .unwrap_or_default();
    refs.lines()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(|name| {
            let wt = worktrees
                .iter()
                .find(|(b, _)| b == name)
                .map(|(_, p)| p.clone());
            (name.to_string(), wt)
        })
        .collect()
}

// ---------------------------------------------------------------------------------------------
// git.preparePullRequestThread
// ---------------------------------------------------------------------------------------------

fn find_local_head_branch(
    cwd: &str,
    pr: &Value,
    info: &HeadRemoteInfo,
    local_pr_branch: &str,
    root_worktree: &str,
    mode: &str,
) -> Result<Option<(String, Option<String>)>, WsErr> {
    let branches = local_branches_with_worktrees(cwd);
    if let Some(found) = branches.iter().find(|(n, _)| n == local_pr_branch) {
        return Ok(Some(found.clone()));
    }
    let head = pr["headBranch"].as_str().unwrap_or("");
    if local_pr_branch == head {
        return Ok(None);
    }
    let candidate = branches.iter().find(|(n, wt)| {
        n == head && wt.is_some() && canonicalize(wt.as_deref().unwrap()) != root_worktree
    });
    let Some(candidate) = candidate else {
        return Ok(None);
    };
    // Guard: a shared branch name does not identify a fork — if both repos are
    // known and differ, local mode errors and worktree mode ignores it.
    let remote_name = config_value(cwd, &format!("branch.{}.remote", candidate.0));
    let actual = remote_repo_nwo(cwd, remote_name.as_deref()).map(|s| s.to_lowercase());
    let expected = head_repo_nwo(pr, info).map(|s| s.to_lowercase());
    if expected.is_some() && actual.is_some() && expected != actual {
        if mode == "local" {
            return Err(err(
                "This branch is checked out in a worktree for a different GitHub repository. Use Worktree to prepare this pull request separately.",
            ));
        }
        return Ok(None);
    }
    Ok(Some(candidate.clone()))
}

fn prepare_pull_request_thread(cwd: &str, payload: &Value) -> Result<Value, WsErr> {
    let _mutation_permit = crate::git_domain::acquire_repository_mutation(cwd)?;
    let reference = normalize_pr_reference(str_arg(payload, "reference")?);
    let mode = str_arg(payload, "mode")?;
    let root_worktree = canonicalize(cwd);
    let raw = gh_pr_view(cwd, &reference, PR_SUMMARY_FIELDS)?;
    let (pr, info) = normalize_pr_summary(&raw);
    let head_branch = pr["headBranch"].as_str().unwrap_or("").to_string();
    let local_pr_branch = local_pr_branch(&pr, &info);

    let before = find_local_head_branch(cwd, &pr, &info, &local_pr_branch, &root_worktree, mode)?;
    let before_path = before
        .as_ref()
        .and_then(|(_, wt)| wt.as_deref().map(canonicalize));
    if let (Some((name, Some(wt))), _) = (&before, before_path.as_deref()) {
        if before_path.as_deref() != Some(root_worktree.as_str()) {
            let details_branch = stdout(wt, &["branch", "--show-current"], "git")
                .ok()
                .map(|s| s.trim().to_string())
                .filter(|s| !s.is_empty())
                .unwrap_or_else(|| head_branch.clone());
            configure_pr_head_upstream(wt, &pr, &info, &details_branch);
            return Ok(json!({
                "pullRequest": pr,
                "branch": name,
                "worktreePath": wt,
            }));
        }
    }

    if mode == "local" {
        gh_run(
            &[
                "pr".into(),
                "checkout".into(),
                reference.clone(),
                "--force".into(),
            ],
            cwd,
        )
        .map_err(gh_err)?;
        let branch = crate::git_domain::current_branch(cwd).unwrap_or_else(|| head_branch.clone());
        configure_pr_head_upstream(cwd, &pr, &info, &branch);
        return Ok(json!({
            "pullRequest": pr,
            "branch": branch,
            "worktreePath": Value::Null,
        }));
    }

    if before_path.as_deref() == Some(root_worktree.as_str()) {
        return Err(err(
            "This PR branch is already checked out in the main repo. Use Local, or switch the main repo off that branch before creating a worktree thread.",
        ));
    }

    materialize_pr_head_branch(cwd, &pr, &info, &local_pr_branch)?;

    let after = find_local_head_branch(cwd, &pr, &info, &local_pr_branch, &root_worktree, mode)?;
    let after_path = after
        .as_ref()
        .and_then(|(_, wt)| wt.as_deref().map(canonicalize));
    if let Some((name, Some(wt))) = &after {
        if after_path.as_deref() != Some(root_worktree.as_str()) {
            let details_branch = stdout(wt, &["branch", "--show-current"], "git")
                .ok()
                .map(|s| s.trim().to_string())
                .filter(|s| !s.is_empty())
                .unwrap_or_else(|| head_branch.clone());
            configure_pr_head_upstream(wt, &pr, &info, &details_branch);
            return Ok(json!({
                "pullRequest": pr,
                "branch": name,
                "worktreePath": wt,
            }));
        }
    }
    if after_path.as_deref() == Some(root_worktree.as_str()) {
        return Err(err(
            "This PR branch is already checked out in the main repo. Use Local, or switch the main repo off that branch before creating a worktree thread.",
        ));
    }

    // gitCore.createWorktree: worktreesDir/repoName/sanitized-branch
    let sanitized = local_pr_branch.replace('/', "-");
    let repo_name = Path::new(cwd)
        .file_name()
        .map(|n| n.to_string_lossy().to_string())
        .unwrap_or_else(|| "repo".to_string());
    let worktree_path = worktrees_dir().join(&repo_name).join(&sanitized);
    let wt = worktree_path.to_string_lossy().to_string();
    let out = git_mutation_output(cwd, &["worktree", "add", &wt, &local_pr_branch])
        .map_err(|e| err(format!("git worktree add failed: {}", e.0)))?;
    if !out.succeeded() {
        return Err(err(format!(
            "git worktree add failed: {}",
            out.stderr.trim().lines().next().unwrap_or("")
        )));
    }
    configure_pr_head_upstream(&wt, &pr, &info, &local_pr_branch);
    Ok(json!({
        "pullRequest": pr,
        "branch": local_pr_branch,
        "worktreePath": wt,
    }))
}

// ---------------------------------------------------------------------------------------------
// git.createDetachedWorktree
// ---------------------------------------------------------------------------------------------

fn parse_transfer_ls_output(out: String) -> Vec<String> {
    out.split('\0')
        .filter(|e| !e.is_empty())
        .filter(|e| {
            let p = e;
            !Path::new(p).is_absolute()
                && *p != ".."
                && !p.starts_with("../")
                && !p.split(['/', '\\']).any(|seg| seg == "..")
        })
        .map(String::from)
        .collect()
}

fn bounded_transfer_read_error(command: &str, output: &BoundedGitOutput) -> WsErr {
    let detail = if output.timed_out {
        "timed out".to_string()
    } else {
        let stderr = output.stderr.trim();
        if stderr.is_empty() {
            format!("exited with code {}", output.code)
        } else {
            stderr.lines().next().unwrap_or("").to_string()
        }
    };
    err(format!("{command} failed: {detail}"))
}

/// Ignored paths matched by a repository-root pattern file such as
/// `.worktreeinclude`. With `collapse_directories`, a directory matched as a
/// whole is listed once (git `--directory`) so it can be linked as one entry.
fn ignored_paths_matching(
    cwd: &str,
    pattern_file: &str,
    collapse_directories: bool,
) -> Result<Vec<String>, WsErr> {
    ignored_paths_matching_with_timeout(
        cwd,
        pattern_file,
        collapse_directories,
        Some(DEFAULT_GIT_TIMEOUT),
    )
}

fn ignored_paths_matching_with_timeout(
    cwd: &str,
    pattern_file: &str,
    collapse_directories: bool,
    timeout: Option<std::time::Duration>,
) -> Result<Vec<String>, WsErr> {
    if !Path::new(cwd).join(pattern_file).is_file() {
        return Ok(Vec::new());
    }
    let exclude_arg = format!("--exclude-from={pattern_file}");
    let mut args: Vec<&str> = vec!["ls-files", "--others", "--ignored", &exclude_arg];
    if collapse_directories {
        args.push("--directory");
    }
    args.push("-z");
    let out = git_bounded_output_with_optional_timeout(
        cwd,
        &args,
        WORKTREE_TRANSFER_MAX_OUTPUT_BYTES,
        timeout,
    )?;
    if !out.succeeded() {
        return Err(bounded_transfer_read_error("git ls-files", &out));
    }
    Ok(parse_transfer_ls_output(out.stdout)
        .into_iter()
        .map(|entry| entry.trim_end_matches('/').to_string())
        .collect())
}

fn transfer_read_required(
    operation: &str,
    cwd: &str,
    args: &[&str],
    timeout: Option<std::time::Duration>,
) -> Result<BoundedGitOutput, WsErr> {
    let output = git_bounded_output_with_optional_timeout(
        cwd,
        args,
        WORKTREE_TRANSFER_MAX_OUTPUT_BYTES,
        timeout,
    )
    .map_err(|error| {
        git_command_error(
            operation,
            cwd,
            args,
            &format!("{} - failed to spawn.", error.0),
        )
    })?;
    finish_required_output(operation, cwd, args, output, None)
}

fn finish_required_output(
    operation: &str,
    cwd: &str,
    args: &[&str],
    output: BoundedGitOutput,
    fallback: Option<&str>,
) -> Result<BoundedGitOutput, WsErr> {
    if output.succeeded() {
        return Ok(output);
    }
    let command = format!("git {}", args.join(" "));
    let stderr = output.stderr.trim();
    let detail = if output.timed_out {
        format!("{command} timed out.")
    } else if !stderr.is_empty() {
        format!("{command} failed: {stderr}")
    } else if let Some(fallback) = fallback {
        fallback.to_string()
    } else {
        format!("{command} failed with code {}.", output.code)
    };
    Err(git_command_error(operation, cwd, args, &detail))
}

fn list_untracked_transfer_paths(
    source: &str,
    timeout: Option<std::time::Duration>,
) -> Result<Vec<String>, WsErr> {
    let args = ["ls-files", "--others", "--exclude-standard", "-z"];
    let output = transfer_read_required(
        "GitCore.listWorktreeTransferPaths.untracked",
        source,
        &args,
        timeout,
    )?;
    Ok(parse_transfer_ls_output(output.stdout))
}

fn list_included_transfer_paths(
    source: &str,
    timeout: Option<std::time::Duration>,
) -> Result<Vec<String>, WsErr> {
    let include_path = Path::new(source).join(".worktreeinclude");
    let is_file = match std::fs::metadata(&include_path) {
        Ok(metadata) => metadata.is_file(),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => false,
        Err(_) => {
            return Err(git_command_error(
                "GitCore.listWorktreeTransferPaths",
                source,
                &["worktree", "include", "read"],
                "could not inspect .worktreeinclude.",
            ));
        }
    };
    if !is_file {
        return Ok(Vec::new());
    }
    let args = [
        "ls-files",
        "--others",
        "--ignored",
        "--exclude-from=.worktreeinclude",
        "-z",
    ];
    let output = transfer_read_required(
        "GitCore.listWorktreeTransferPaths.included",
        source,
        &args,
        timeout,
    )?;
    Ok(parse_transfer_ls_output(output.stdout))
}

/// `WorktreeTransferPlan`: which local files a new worktree receives from its
/// source checkout, and how. `.worktreelink` paths not also claimed by copy
/// are linked, never copied; a path both files name is copied.
fn worktree_transfer_plan(
    source: &str,
    timeout: Option<std::time::Duration>,
) -> Result<(Vec<String>, Vec<String>), WsErr> {
    let mut copy_paths = list_untracked_transfer_paths(source, timeout)?;
    copy_paths.extend(list_included_transfer_paths(source, timeout)?);
    copy_paths.sort();
    copy_paths.dedup();

    let linked = ignored_paths_matching_with_timeout(source, ".worktreelink", true, timeout)?;
    let is_copied = |entry: &str| {
        copy_paths
            .iter()
            .any(|copied| copied == entry || copied.starts_with(&format!("{entry}/")))
    };
    let mut link_paths: Vec<String> = linked
        .into_iter()
        .filter(|entry| !entry.is_empty() && !is_copied(entry))
        .collect();
    link_paths.sort();
    link_paths.dedup();
    Ok((copy_paths, link_paths))
}

/// Link one path into a worktree. A source that is itself a symlink is
/// re-pointed at its target rather than chained, so removing one worktree
/// never breaks another's link. Falls back to a copy when the symlink is
/// refused (EPERM/EACCES/ENOTSUP/EINVAL), mirroring upstream behavior on
/// filesystems that restrict symlinks.
fn link_worktree_path(source: &Path, target: &Path) -> Result<&'static str, WsErr> {
    let meta = std::fs::symlink_metadata(source)
        .map_err(|e| err(format!("could not inspect {}: {e}", source.display())))?;
    let link_target = if meta.file_type().is_symlink() {
        let raw = std::fs::read_link(source)
            .map_err(|e| err(format!("could not read link {}: {e}", source.display())))?;
        if raw.is_absolute() {
            raw
        } else {
            source
                .parent()
                .map(|p| p.join(&raw))
                .unwrap_or(raw)
        }
    } else {
        source.to_path_buf()
    };
    if let Some(parent) = target.parent() {
        std::fs::create_dir_all(parent)
            .map_err(|e| err(format!("could not prepare {}: {e}", target.display())))?;
    }
    #[cfg(unix)]
    let link_result = std::os::unix::fs::symlink(&link_target, target);
    #[cfg(not(unix))]
    let link_result = {
        if meta.is_dir() {
            std::os::windows::fs::symlink_dir(&link_target, target)
        } else {
            std::os::windows::fs::symlink_file(&link_target, target)
        }
    };
    match link_result {
        Ok(()) => Ok("linked"),
        Err(e) => {
            use std::io::ErrorKind;
            let recoverable = matches!(
                e.kind(),
                ErrorKind::PermissionDenied | ErrorKind::Unsupported | ErrorKind::InvalidInput
            ) || e.raw_os_error().is_some_and(|code| code == 1 || code == 13);
            if !recoverable {
                return Err(err(format!(
                    "could not link {} into the detached worktree: {e}",
                    source.display()
                )));
            }
            copy_preserve(source, target).map_err(|e| {
                err(format!(
                    "could not copy {} into the detached worktree: {e}",
                    source.display()
                ))
            })?;
            Ok("copied")
        }
    }
}

/// Before `git worktree remove`: unlink every `.worktreelink` symlink the
/// worktree holds. On Windows git descends into junctions and would delete the
/// shared target; unlinking first keeps removal safe everywhere. Only entries
/// that are actually symlinks are touched — copied paths are real directories
/// and belong to the worktree removal itself.
pub(crate) fn detach_worktree_links(worktree: &str) -> Result<(), WsErr> {
    if !Path::new(worktree).exists() {
        return Ok(());
    }
    // Prefer the creation-time marker: it is immune to edits of the pattern
    // file made after the worktree existed. Legacy worktrees without a marker
    // fall back to scanning `.worktreelink`.
    let managed = read_managed_worktree_links(worktree);
    let link_paths: Vec<String> = if !managed.is_empty() {
        managed.into_iter().map(|(path, _kind)| path).collect()
    } else {
        ignored_paths_matching(worktree, ".worktreelink", true)?
    };
    for rel in link_paths {
        if rel.is_empty() {
            continue;
        }
        let absolute = Path::new(worktree).join(&rel);
        if let Ok(meta) = std::fs::symlink_metadata(&absolute) {
            if meta.file_type().is_symlink() {
                std::fs::remove_file(&absolute).map_err(|e| {
                    err(format!(
                        "could not detach linked path {rel} before removing the worktree: {e}"
                    ))
                })?;
            }
        }
    }
    Ok(())
}

/// Managed-link marker written into the worktree's git dir at creation time,
/// mirroring upstream `WORKTREE_LINK_MARKER`. The marker records exactly which
/// paths were linked so removal stays correct even when the user edits or
/// deletes `.worktreelink` after the worktree exists.
const WORKTREE_LINK_MARKER: &str = "synara-worktree-links.json";

fn worktree_link_marker_path(worktree: &str) -> Result<std::path::PathBuf, WsErr> {
    let out = git_default_read_output(worktree, &["rev-parse", "--absolute-git-dir"])?;
    if !out.succeeded() {
        return Err(err(format!(
            "could not resolve the worktree git dir: {}",
            out.stderr.trim()
        )));
    }
    let git_dir = out.stdout.trim().to_string();
    Ok(Path::new(&git_dir).join(WORKTREE_LINK_MARKER))
}

fn write_managed_worktree_links(worktree: &str, links: &[(String, String)]) -> Result<(), WsErr> {
    if links.is_empty() {
        return Ok(());
    }
    let marker_path = worktree_link_marker_path(worktree)?;
    let entries: Vec<Value> = links
        .iter()
        .map(|(path, kind)| json!({"path": path, "kind": kind}))
        .collect();
    let body = json!({"version": 1, "links": entries});
    let text = serde_json::to_string_pretty(&body)
        .map_err(|e| err(format!("could not encode the worktree link marker: {e}")))?;
    std::fs::write(&marker_path, text)
        .map_err(|e| err(format!("could not write the worktree link marker: {e}")))
}

/// Managed links recorded at creation time. Missing or invalid marker means
/// the worktree predates the marker scheme — callers fall back to scanning
/// the pattern file.
fn read_managed_worktree_links(worktree: &str) -> Vec<(String, String)> {
    let Ok(marker_path) = worktree_link_marker_path(worktree) else {
        return Vec::new();
    };
    let Ok(text) = std::fs::read_to_string(&marker_path) else {
        return Vec::new();
    };
    let Ok(parsed) = serde_json::from_str::<Value>(&text) else {
        return Vec::new();
    };
    if parsed.get("version").and_then(Value::as_u64) != Some(1) {
        return Vec::new();
    }
    parsed
        .get("links")
        .and_then(Value::as_array)
        .map(|entries| {
            entries
                .iter()
                .filter_map(|entry| {
                    let path = entry.get("path").and_then(Value::as_str)?.to_string();
                    let kind = entry
                        .get("kind")
                        .and_then(Value::as_str)
                        .unwrap_or("dir")
                        .to_string();
                    if path.is_empty()
                        || Path::new(&path).is_absolute()
                        || path.split(['/', '\\']).any(|seg| seg == "..")
                    {
                        return None;
                    }
                    Some((path, kind))
                })
                .collect()
        })
        .unwrap_or_default()
}

pub(crate) fn copy_checkout_changes(source: &str, worktree: &str) -> Result<(), WsErr> {
    let patch_args = [
        "diff",
        "--binary",
        "--full-index",
        "--no-color",
        "--no-ext-diff",
        "--no-textconv",
        "--src-prefix=a/",
        "--dst-prefix=b/",
        "HEAD",
        "--",
    ];
    let patch = transfer_read_required(
        "GitCore.copyCheckoutChanges.patch",
        source,
        &patch_args,
        None,
    )?;
    let patch_bytes = patch.stdout.as_bytes();
    let (transfer_paths, link_paths) = worktree_transfer_plan(source, None)?;

    if !patch_bytes.is_empty() {
        let tmp = std::env::temp_dir().join(format!(
            "synara-worktree-patch-{}-{}",
            std::process::id(),
            crate::os_random::random_hex(6)
        ));
        let guard = scopeguard_tmp(&tmp);
        std::fs::create_dir_all(&tmp).map_err(|_| {
            git_command_error(
                "GitCore.copyCheckoutChanges",
                source,
                &["worktree", "copy", "changes"],
                "could not create a temporary patch directory.",
            )
        })?;
        let patch_path = tmp.join("changes.patch");
        std::fs::write(&patch_path, patch_bytes).map_err(|_| {
            git_command_error(
                "GitCore.copyCheckoutChanges",
                source,
                &["worktree", "copy", "changes"],
                "could not write the temporary worktree patch.",
            )
        })?;
        let patch_path_string = patch_path.to_string_lossy().to_string();
        let apply_args = ["apply", "--whitespace=nowarn", patch_path_string.as_str()];
        let apply_result =
            git_mutation_required("GitCore.copyCheckoutChanges.apply", worktree, &apply_args, None);
        drop(guard);
        apply_result?;
    }

    let wt_root = Path::new(worktree);
    let mut created: Vec<PathBuf> = Vec::new();
    let mut linked_kinds: Vec<(String, String)> = Vec::new();
    let transfer_result = (|| -> Result<(), WsErr> {
    for rel in &transfer_paths {
        if rel.ends_with('/') {
            continue; // opaque nested repo / linked worktree
        }
        let src = Path::new(source).join(rel);
        // skip anything that lives inside the target worktree
        let rel_to_target = pathdiff(src.canonicalize().unwrap_or(src.clone()), wt_root);
        if !(rel_to_target == Path::new("..")
            || rel_to_target.starts_with("..")
            || rel_to_target.is_absolute())
        {
            continue;
        }
        let dst = wt_root.join(rel);
        let copy_error = || {
            git_command_error(
                "GitCore.copyCheckoutChanges",
                source,
                &["worktree", "copy", rel],
                &format!("could not copy {rel} into the detached worktree."),
            )
        };
        if dst.exists() || dst.symlink_metadata().is_ok() {
            return Err(copy_error());
        }
        if let Some(parent) = dst.parent() {
            std::fs::create_dir_all(parent).map_err(|_| copy_error())?;
        }
        copy_preserve(&src, &dst).map_err(|_| copy_error())?;
        created.push(dst);
    }

    for rel in &link_paths {
        if rel.is_empty() {
            continue;
        }
        let src = Path::new(source).join(rel);
        let rel_to_target = pathdiff(src.canonicalize().unwrap_or(src.clone()), wt_root);
        if !(rel_to_target == Path::new("..")
            || rel_to_target.starts_with("..")
            || rel_to_target.is_absolute())
        {
            continue;
        }
        let dst = wt_root.join(rel);
        if dst.exists() || dst.symlink_metadata().is_ok() {
            return Err(err(format!(
                "could not link {rel} into the detached worktree."
            )));
        }
        link_worktree_path(&src, &dst)?;
        let kind = if std::fs::symlink_metadata(&src)
            .map(|m| m.is_dir())
            .unwrap_or(false)
        {
            "dir"
        } else {
            "file"
        };
        linked_kinds.push((rel.clone(), kind.to_string()));
        created.push(dst);
    }
    Ok(())
    })();
    if let Err(error) = transfer_result {
        // Restore-on-failure: remove anything this transfer already created so
        // a half-linked worktree never strands shared paths or orphaned copies.
        for path in created.iter().rev() {
            let meta = std::fs::symlink_metadata(path);
            match meta {
                Ok(m) if m.file_type().is_symlink() || m.is_file() => {
                    let _ = std::fs::remove_file(path);
                }
                Ok(m) if m.is_dir() => {
                    let _ = std::fs::remove_dir_all(path);
                }
                _ => {}
            }
        }
        return Err(error);
    }
    write_managed_worktree_links(worktree, &linked_kinds)?;
    Ok(())
}

struct TmpGuard(PathBuf);
fn scopeguard_tmp(p: &Path) -> TmpGuard {
    TmpGuard(p.to_path_buf())
}
impl Drop for TmpGuard {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

fn pathdiff(from: PathBuf, to: &Path) -> PathBuf {
    let to_abs = to.canonicalize().unwrap_or_else(|_| to.to_path_buf());
    let from_abs = from;
    let mut result = PathBuf::new();
    let mut fi = from_abs.components().peekable();
    let mut ti = to_abs.components().peekable();
    loop {
        match (fi.peek(), ti.peek()) {
            (Some(a), Some(b)) if a == b => {
                fi.next();
                ti.next();
            }
            (Some(_), Some(_)) => {
                result.push("..");
                ti.next();
            }
            (Some(_), None) => {
                result.push("..");
                fi.next();
            }
            (None, Some(t)) => {
                result.push(t.as_os_str());
                ti.next();
            }
            (None, None) => break,
        }
    }
    if result.as_os_str().is_empty() {
        PathBuf::from("")
    } else {
        result
    }
}

fn copy_preserve(src: &Path, dst: &Path) -> Result<(), std::io::Error> {
    let meta = std::fs::symlink_metadata(src)?;
    if meta.file_type().is_symlink() {
        let target = std::fs::read_link(src)?;
        #[cfg(unix)]
        std::os::unix::fs::symlink(&target, dst)?;
        #[cfg(not(unix))]
        {
            if std::fs::metadata(src).map(|m| m.is_dir()).unwrap_or(false) {
                std::os::windows::fs::symlink_dir(&target, dst)?;
            } else {
                std::os::windows::fs::symlink_file(&target, dst)?;
            }
        }
        return Ok(());
    }
    if meta.is_dir() {
        std::fs::create_dir_all(dst)?;
        std::fs::set_permissions(dst, meta.permissions())?;
        for entry in std::fs::read_dir(src)? {
            let entry = entry?;
            copy_preserve(&entry.path(), &dst.join(entry.file_name()))?;
        }
        return Ok(());
    }
    std::fs::copy(src, dst)?;
    std::fs::set_permissions(dst, meta.permissions())?;
    Ok(())
}

fn create_detached_worktree(cwd: &str, payload: &Value) -> Result<Value, WsErr> {
    crate::git_domain::create_detached_worktree_core(cwd, payload, &mut |_| {})
}

/// Detached worktree creation with upstream `GitWorktreeSetupProgressEvent`
/// emission: `phase_started` for branch/worktree/copy-changes in execution
/// order, then the terminal `completed` carrying the result.
pub(crate) fn create_detached_worktree_streaming(
    cwd: &str,
    payload: &Value,
    progress: &mut dyn FnMut(Value),
) -> Result<Value, WsErr> {
    crate::git_domain::create_detached_worktree_streaming(cwd, payload, progress)
}

#[derive(Clone)]
struct CommitSuggestion {
    subject: String,
    body: String,
    branch: Option<String>,
}

fn parse_custom_commit_message(raw: &str) -> Option<(String, String)> {
    let normalized = raw.replace("\r\n", "\n").trim().to_string();
    if normalized.is_empty() {
        return None;
    }
    let mut lines = normalized.split('\n');
    let subject = lines.next().unwrap_or("").trim().to_string();
    if subject.is_empty() {
        return None;
    }
    let body = lines.collect::<Vec<_>>().join("\n").trim().to_string();
    Some((subject, body))
}

fn summarize_path_for_commit_subject(file_path: &str) -> String {
    let trimmed = file_path.trim();
    if trimmed.is_empty() {
        return "project files".to_string();
    }
    trimmed
        .split('/')
        .filter(|segment| !segment.is_empty())
        .last()
        .unwrap_or(trimmed)
        .to_string()
}

fn derive_fallback_commit_subject(staged_summary: &str) -> String {
    let lines: Vec<&str> = staged_summary
        .lines()
        .map(str::trim)
        .filter(|line| !line.is_empty())
        .collect();
    if lines.is_empty() {
        return "Update project files".to_string();
    }
    let first_entry: Vec<&str> = lines[0].split('\t').collect();
    let raw_status = first_entry.first().unwrap_or(&"").trim().to_uppercase();
    let first_path = first_entry.last().unwrap_or(&"").trim();
    let file_label = summarize_path_for_commit_subject(first_path);
    if lines.len() == 1 {
        if raw_status.starts_with('A') {
            return format!("Add {file_label}");
        }
        if raw_status.starts_with('D') {
            return format!("Remove {file_label}");
        }
        if raw_status.starts_with('R') {
            return format!("Rename {file_label}");
        }
        return format!("Update {file_label}");
    }
    let mut unique_top_level = Vec::<String>::new();
    for line in lines {
        let file_path = line.split('\t').last().unwrap_or("").trim();
        let top = file_path.split('/').next().unwrap_or("").trim();
        if !top.is_empty() && !unique_top_level.iter().any(|existing| existing == top) {
            unique_top_level.push(top.to_string());
        }
    }
    if unique_top_level.len() == 1 {
        format!("Update {} files", unique_top_level[0])
    } else {
        "Update project files".to_string()
    }
}

fn fallback_commit_suggestion(staged_summary: &str, include_branch: bool) -> CommitSuggestion {
    let subject = derive_fallback_commit_subject(staged_summary);
    CommitSuggestion {
        branch: include_branch.then(|| crate::textgen::sanitize_feature_branch_name(&subject)),
        subject,
        body: String::new(),
    }
}

fn stage_commit_files(
    cwd: &str,
    file_paths: &[String],
    index: Option<&Path>,
) -> Result<(), WsErr> {
    let mut args = vec!["--literal-pathspecs", "add", "-A"];
    if !file_paths.is_empty() {
        if file_paths.iter().any(|path| path.contains('\0')) {
            return Err(err("Selected file paths cannot contain NUL characters."));
        }
        if file_paths.iter().any(|path| !crate::git_domain::workspace_relative_path_safe(path)) {
            return Err(err("Selected files must be workspace-relative paths."));
        }
        // Preview only the selected files. Keep other staged work in the real index.
        if index.is_some() {
            let base = if read_head_ref(cwd).is_some() { "HEAD" } else { "--empty" };
            let reset = git_index_output(cwd, &["read-tree", base], index)?;
            if !reset.succeeded() {
                return Err(err(format!("git read-tree failed: {}", reset.stderr.trim())));
            }
        }
        args.push("--");
        args.extend(file_paths.iter().map(String::as_str));
    }
    let output = git_index_output(cwd, &args, index)
        .map_err(|e| err(format!("git add failed: {}", e.0)))?;
    if !output.succeeded() {
        return Err(err(format!("git add failed: {}", output.stderr.trim())));
    }
    Ok(())
}

fn index_tree(cwd: &str, index: Option<&Path>) -> Result<String, WsErr> {
    let result = git_index_output(cwd, &["write-tree"], index)?;
    if !result.succeeded() {
        return Err(err(format!("git write-tree failed: {}", result.stderr.trim())));
    }
    Ok(result.stdout.trim().to_owned())
}

// Never stage the user's files just to show a provider the proposed commit.
fn prepare_commit_context(
    cwd: &str,
    file_paths: &[String],
) -> Result<Option<(String, String, String)>, WsErr> {
    let guard = crate::git_domain::copy_git_index(cwd)
        .map_err(|e| err(format!("git add failed: {}", e.0)))?;
    let path = guard.path();
    let index = Some(path.as_path());
    stage_commit_files(cwd, file_paths, index)?;
    let summary_output = git_index_output(cwd, &["diff", "--cached", "--name-status"], index)?;
    if !summary_output.succeeded() {
        return Err(err(format!(
            "git diff: {}",
            summary_output
                .stderr
                .trim()
                .lines()
                .next()
                .unwrap_or("git failed")
        )));
    }
    let staged_summary = summary_output.stdout.trim().to_string();
    if staged_summary.is_empty() {
        return Ok(None);
    }
    let patch_output = git_index_output(
        cwd,
        &[
            "diff",
            "--cached",
            "--patch",
            "--minimal",
            "--no-ext-diff",
            "--no-textconv",
        ],
        index,
    )?;
    if !patch_output.succeeded() {
        return Err(err(format!(
            "git diff: {}",
            patch_output
                .stderr
                .trim()
                .lines()
                .next()
                .unwrap_or("git failed")
        )));
    }
    Ok(Some((staged_summary, patch_output.stdout, index_tree(cwd, index)?)))
}

pub(crate) fn configured_git_textgen_payload(payload: &Value) -> Value {
    if payload
        .get("textGenerationModelSelection")
        .is_some_and(Value::is_object)
    {
        return payload.clone();
    }
    let settings = crate::server_settings::current();
    let mut generation = payload.clone();
    generation["textGenerationModelSelection"] = settings["textGenerationModelSelection"].clone();
    generation
}

fn recent_pull_request_titles(cwd: &str) -> Vec<String> {
    let args = [
        "pr".to_string(),
        "list".to_string(),
        "--state".to_string(),
        "all".to_string(),
        "--limit".to_string(),
        "10".to_string(),
        "--json".to_string(),
        "title".to_string(),
    ];
    let Ok(output) = crate::github_inbox::with_github_read(|| {
        crate::github_inbox::gh_run_with_options(
            &args,
            cwd,
            crate::github_inbox::GhRunOptions {
                timeout: std::time::Duration::from_millis(2500),
                max_buffer_bytes: 16_000,
                ..crate::github_inbox::GhRunOptions::default()
            },
        )
    }) else {
        return Vec::new();
    };
    serde_json::from_str::<Value>(&output.stdout)
        .ok()
        .and_then(|rows| rows.as_array().cloned())
        .map(|rows| {
            rows.iter()
                .filter_map(|row| row.get("title"))
                .filter_map(Value::as_str)
                .map(str::to_string)
                .collect()
        })
        .unwrap_or_default()
}

fn repository_writing_preferences(cwd: &str) -> Value {
    let settings = crate::server_settings::current();
    let style = settings
        .get("sourceControlWritingStyle")
        .and_then(Value::as_str)
        .unwrap_or("repository")
        .to_string();
    let custom = settings
        .get("sourceControlCustomInstructions")
        .and_then(Value::as_str)
        .unwrap_or("")
        .to_string();
    let recent_commit_subjects = if style == "repository" {
        stdout(cwd, &["log", "-10", "--pretty=%s"], "git log")
            .map(|output| {
                output
                    .lines()
                    .map(str::trim)
                    .filter(|line| !line.is_empty())
                    .map(str::to_string)
                    .collect::<Vec<_>>()
            })
            .unwrap_or_default()
    } else {
        Vec::new()
    };
    let recent_pr_titles = if style == "repository" {
        recent_pull_request_titles(cwd)
    } else {
        Vec::new()
    };
    json!({
        "style": style,
        "customInstructions": custom,
        "recentCommitSubjects": recent_commit_subjects,
        "recentPrTitles": recent_pr_titles,
    })
}

fn resolve_commit_suggestion(
    cwd: &str,
    branch: Option<&str>,
    custom_message: Option<&str>,
    payload: &Value,
    include_branch: bool,
    staged_summary: &str,
    staged_patch: &str,
) -> Result<CommitSuggestion, WsErr> {
    if let Some(custom) = custom_message.and_then(parse_custom_commit_message) {
        let (subject, body) = custom;
        return Ok(CommitSuggestion {
            branch: include_branch.then(|| crate::textgen::sanitize_feature_branch_name(&subject)),
            subject,
            body,
        });
    }
    let prompt = crate::textgen::build_commit_message_prompt(
        branch,
        staged_summary,
        staged_patch,
        include_branch,
        Some(&repository_writing_preferences(cwd)),
    );
    let schema = if include_branch {
        json!({
            "type": "object",
            "properties": {
                "subject": {"type": "string"},
                "body": {"type": "string"},
                "branch": {"type": "string"},
            },
            "required": ["subject", "body", "branch"],
        })
    } else {
        json!({
            "type": "object",
            "properties": {
                "subject": {"type": "string"},
                "body": {"type": "string"},
            },
            "required": ["subject", "body"],
        })
    };
    let phase = if include_branch { "branch" } else { "commit" };
    let generated = crate::git_action_registry::with_generation(
        payload["actionId"].as_str().unwrap_or_default(),
        phase,
        "Generating commit message...",
        |cancel| crate::textgen::generate_json(&prompt, &schema, payload, Some(cancel)),
    ).ok_or_else(|| err("Generation cancelled."))?;
    Ok(match generated {
        Ok(generated)
            if generated.get("subject").is_some_and(Value::is_string)
                && generated.get("body").is_some_and(Value::is_string)
                && (!include_branch || generated.get("branch").is_some_and(Value::is_string)) =>
        {
            let subject = generated
                .get("subject")
                .and_then(Value::as_str)
                .map(crate::textgen::sanitize_commit_subject)
                .unwrap_or_else(|| "Update project files".to_string());
            CommitSuggestion {
                branch: if include_branch {
                    generated
                        .get("branch")
                        .and_then(Value::as_str)
                        .map(str::to_string)
                        .or_else(|| Some(crate::textgen::sanitize_feature_branch_name(&subject)))
                } else {
                    None
                },
                subject,
                body: generated
                    .get("body")
                    .and_then(Value::as_str)
                    .unwrap_or("")
                    .trim()
                    .to_string(),
            }
        }
        Err(error) if payload["textGenerationModelSelection"].is_object() => return Err(error),
        Ok(_) => return Err(err("Invalid generated commit message.")),
        Err(_) => fallback_commit_suggestion(staged_summary, include_branch),
    })
}

fn conflict_component(existing: &std::collections::HashSet<String>, name: &str) -> Option<usize> {
    let components: Vec<&str> = name.split('/').collect();
    for index in 0..components.len() {
        if existing.contains(&components[..=index].join("/").to_lowercase()) {
            return Some(index);
        }
    }
    if existing
        .iter()
        .any(|branch| branch.starts_with(&format!("{name}/")))
    {
        return Some(components.len() - 1);
    }
    None
}

fn resolve_unique_branch_name(existing_branch_names: &[String], resolved_base: &str) -> String {
    let existing: std::collections::HashSet<String> = existing_branch_names
        .iter()
        .map(|branch| branch.to_lowercase())
        .collect();
    let Some(mut component) = conflict_component(&existing, resolved_base) else {
        return resolved_base.to_string();
    };
    let components: Vec<&str> = resolved_base.split('/').collect();
    let mut suffix = 2;
    loop {
        let mut candidate_components: Vec<String> =
            components.iter().map(|component| component.to_string()).collect();
        candidate_components[component] = format!("{}-{suffix}", components[component]);
        let candidate = candidate_components.join("/");
        match conflict_component(&existing, &candidate) {
            None => return candidate,
            Some(conflict) if conflict < component => {
                component = conflict;
                suffix = 2;
            }
            _ => suffix += 1,
        }
    }
}

fn resolve_auto_feature_branch_name(existing: &[String], preferred: Option<&str>) -> String {
    let preferred = preferred.map(str::trim).filter(|value| !value.is_empty());
    let base = crate::textgen::sanitize_feature_branch_name(preferred.unwrap_or("feature/update"));
    resolve_unique_branch_name(existing, &base)
}

fn local_branch_names(cwd: &str) -> Vec<String> {
    stdout(cwd, &["branch", "--format=%(refname:short)"], "git branch")
        .map(|output| {
            output
                .lines()
                .map(str::trim)
                .filter(|line| !line.is_empty())
                .map(str::to_string)
                .collect()
        })
        .unwrap_or_default()
}

fn read_range_context(cwd: &str, base_branch: &str) -> Result<(String, String, String), WsErr> {
    let range = format!("{base_branch}..HEAD");
    let commit_summary = stdout(cwd, &["log", "--oneline", &range], "git log")?;
    let diff_summary = stdout(cwd, &["diff", "--stat", &range], "git diff")?;
    let diff_patch = stdout(
        cwd,
        &[
            "diff",
            "--patch",
            "--minimal",
            "--no-ext-diff",
            "--no-textconv",
            &range,
        ],
        "git diff",
    )?;
    Ok((commit_summary, diff_summary, diff_patch))
}

#[derive(Clone)]
struct GitTreeEntry {
    mode: String,
    entry_type: String,
    object_id: String,
    name: String,
}

fn is_lowercase_hex_object_id(value: &str) -> bool {
    (40..=64).contains(&value.len())
        && value
            .bytes()
            .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
}

fn parse_git_tree_entries(output: &[u8]) -> Vec<GitTreeEntry> {
    output
        .split(|byte| *byte == 0)
        .filter_map(|record| {
            if record.is_empty() {
                return None;
            }
            let text = String::from_utf8_lossy(record);
            let (meta, name) = text.split_once('\t')?;
            let mut parts = meta.split_whitespace();
            let mode = parts.next()?.to_string();
            let entry_type = parts.next()?.to_string();
            let object_id = parts.next()?.to_string();
            if !is_lowercase_hex_object_id(&object_id)
                || (entry_type != "blob" && entry_type != "tree")
            {
                return None;
            }
            Some(GitTreeEntry {
                mode,
                entry_type,
                object_id,
                name: name.to_string(),
            })
        })
        .collect()
}

#[derive(Debug)]
pub(crate) struct BoundedGitOutput {
    pub(crate) code: i32,
    pub(crate) stdout: String,
    pub(crate) stderr: String,
    pub(crate) timed_out: bool,
}

impl BoundedGitOutput {
    pub(crate) fn succeeded(&self) -> bool {
        !self.timed_out && self.code == 0
    }
}

const DEFAULT_MAX_OUTPUT_BYTES: usize = 1_000_000;
const DEFAULT_GIT_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(30);
const WORKTREE_TRANSFER_MAX_OUTPUT_BYTES: usize = 64 * 1024 * 1024;

/// Run git through the shared process boundary with bounded stdout/stderr
/// capture, mirroring upstream `executeGit` with `maxOutputBytes` in the
/// default `"error"` output mode: the child is terminated once either stream
/// exceeds the cap instead of buffering unbounded output first.
fn git_bounded_output_with_timeout(
    cwd: &str,
    args: &[&str],
    max_output_bytes: usize,
    timeout: std::time::Duration,
) -> Result<BoundedGitOutput, WsErr> {
    git_bounded_output_with_optional_timeout(cwd, args, max_output_bytes, Some(timeout))
}

fn git_bounded_output_with_optional_timeout(
    cwd: &str,
    args: &[&str],
    max_output_bytes: usize,
    timeout: Option<std::time::Duration>,
) -> Result<BoundedGitOutput, WsErr> {
    git_bounded_output_with_optional_timeout_and_mode(
        cwd,
        args,
        max_output_bytes,
        timeout,
        crate::process_command::CliOutputMode::Error,
        None,
    )
}

fn git_bounded_output_with_optional_timeout_and_mode(
    cwd: &str,
    args: &[&str],
    max_output_bytes: usize,
    timeout: Option<std::time::Duration>,
    output_mode: crate::process_command::CliOutputMode,
    index: Option<&Path>,
) -> Result<BoundedGitOutput, WsErr> {
    let _admission = crate::git_command_admission::acquire("git", cwd, args, timeout.is_none())?;
    let mut command = Command::new("git");
    if let Some(path) = index {
        command.env("GIT_INDEX_FILE", path);
    }
    command
        .arg("-C")
        .arg(cwd)
        .args(args)
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped());
    let options = crate::process_command::CliCommandOptions {
        max_buffer_bytes: max_output_bytes,
        output_mode,
    };
    let output = match timeout {
        Some(timeout) => crate::process_command::run_command_capture_with_timeout(
            command, timeout, None, options,
        ),
        None => crate::process_command::run_command_capture_without_timeout(command, None, options),
    }
    .map_err(|error| err(error.message().to_string()))?;
    Ok(BoundedGitOutput {
        code: output.code,
        stdout: output.stdout,
        stderr: output.stderr,
        timed_out: output.timed_out,
    })
}

/// Local git mutation using upstream `GIT_MUTATION_OPTIONS`: no timeout and
/// truncated stdout/stderr capture bounded by `DEFAULT_MAX_OUTPUT_BYTES`.
pub(crate) fn git_mutation_output(cwd: &str, args: &[&str]) -> Result<BoundedGitOutput, WsErr> {
    git_index_output(cwd, args, None)
}

fn git_index_output(cwd: &str, args: &[&str], index: Option<&Path>) -> Result<BoundedGitOutput, WsErr> {
    git_bounded_output_with_optional_timeout_and_mode(
        cwd,
        args,
        DEFAULT_MAX_OUTPUT_BYTES,
        None,
        crate::process_command::CliOutputMode::Truncate,
        index,
    )
}

fn git_bounded_output(
    cwd: &str,
    args: &[&str],
    max_output_bytes: usize,
) -> Result<BoundedGitOutput, WsErr> {
    git_bounded_output_with_timeout(cwd, args, max_output_bytes, DEFAULT_GIT_TIMEOUT)
}

/// Local git read using upstream `DEFAULT_MAX_OUTPUT_BYTES` and the default
/// `DEFAULT_TIMEOUT_MS` (30s) in the `"error"` output mode.
fn git_default_read_output(cwd: &str, args: &[&str]) -> Result<BoundedGitOutput, WsErr> {
    git_bounded_output(cwd, args, DEFAULT_MAX_OUTPUT_BYTES)
}

pub(crate) fn git_read_output_with_timeout(
    cwd: &str,
    args: &[&str],
    timeout: std::time::Duration,
) -> Result<BoundedGitOutput, WsErr> {
    git_bounded_output_with_timeout(cwd, args, DEFAULT_MAX_OUTPUT_BYTES, timeout)
}

pub(crate) fn git_command_error(
    operation: &str,
    cwd: &str,
    args: &[&str],
    detail: &str,
) -> WsErr {
    err(format!(
        "Git command failed in {operation}: git {} ({cwd}) - {detail}",
        args.join(" ")
    ))
}

fn git_command_timed_out_error(operation: &str, cwd: &str, args: &[&str]) -> WsErr {
    let command = format!("git {}", args.join(" "));
    git_command_error(operation, cwd, args, &format!("{command} timed out."))
}

/// Run `git` with upstream `executeGit` semantics for allowNonZeroExit: timeout
/// and spawn failures are errors, while a non-zero exit is returned to the
/// caller to inspect.
pub(crate) fn git_timed_output(
    operation: &str,
    cwd: &str,
    args: &[&str],
    timeout: std::time::Duration,
) -> Result<BoundedGitOutput, WsErr> {
    match git_read_output_with_timeout(cwd, args, timeout) {
        Ok(output) if output.timed_out => Err(git_command_timed_out_error(operation, cwd, args)),
        Ok(output) => Ok(output),
        Err(error) => Err(git_command_error(
            operation,
            cwd,
            args,
            &format!("{} - failed to spawn.", error.0),
        )),
    }
}

/// Run `git` and require exit code 0, producing the upstream GitCommandError
/// message with either trimmed stderr, a fallback detail, or the code form.
pub(crate) fn git_timed_output_required(
    operation: &str,
    cwd: &str,
    args: &[&str],
    timeout: std::time::Duration,
    fallback_error: Option<&str>,
) -> Result<BoundedGitOutput, WsErr> {
    let output = git_timed_output(operation, cwd, args, timeout)?;
    if output.code == 0 {
        return Ok(output);
    }
    let stderr = output.stderr.trim();
    let detail = if !stderr.is_empty() {
        stderr.to_string()
    } else if let Some(fallback) = fallback_error {
        fallback.to_string()
    } else {
        format!("git {} failed: code={}", args.join(" "), output.code)
    };
    Err(git_command_error(operation, cwd, args, &detail))
}

/// Run a default-timeout git command and require exit code 0 using upstream
/// `executeGit`'s error detail (command label plus stderr or exit code).
pub(crate) fn git_default_required(
    operation: &str,
    cwd: &str,
    args: &[&str],
) -> Result<BoundedGitOutput, WsErr> {
    let output = git_timed_output(operation, cwd, args, DEFAULT_GIT_TIMEOUT)?;
    finish_required_output(operation, cwd, args, output, None)
}

/// Run a mutation git command (upstream `GIT_MUTATION_OPTIONS`: no timeout,
/// truncating capture) and require exit code 0 with upstream error detail.
pub(crate) fn git_mutation_required(
    operation: &str,
    cwd: &str,
    args: &[&str],
    fallback_error: Option<&str>,
) -> Result<BoundedGitOutput, WsErr> {
    let output = git_mutation_output(cwd, args).map_err(|error| {
        git_command_error(
            operation,
            cwd,
            args,
            &format!("{} - failed to spawn.", error.0),
        )
    })?;
    finish_required_output(operation, cwd, args, output, fallback_error)
}

fn resolve_pr_template_tree_id(cwd: &str, treeish: &str) -> Option<String> {
    const RESOLVE_TREE_MAX_BYTES: usize = 256;
    let tree_object = format!("{treeish}^{{tree}}");
    let output = git_bounded_output(
        cwd,
        &["rev-parse", "--verify", "--end-of-options", &tree_object],
        RESOLVE_TREE_MAX_BYTES,
    )
    .ok()?;
    if !output.succeeded() {
        return None;
    }
    let object_id = output.stdout;
    let object_id = object_id.trim();
    is_lowercase_hex_object_id(object_id).then(|| object_id.to_string())
}

fn list_git_tree_entries(cwd: &str, object_id: &str) -> Option<Vec<GitTreeEntry>> {
    const TREE_LIST_MAX_BYTES: usize = 100_000;
    let output = git_bounded_output(cwd, &["ls-tree", "-z", object_id], TREE_LIST_MAX_BYTES).ok()?;
    if !output.succeeded() {
        return None;
    }
    Some(parse_git_tree_entries(output.stdout.as_bytes()))
}

fn list_child_tree_entries(
    cwd: &str,
    entries: &[GitTreeEntry],
    directory: &str,
) -> Option<Vec<GitTreeEntry>> {
    if let Some(tree) = entries.iter().find(|entry| {
        entry.entry_type == "tree" && entry.mode == "040000" && entry.name == directory
    }) {
        list_git_tree_entries(cwd, &tree.object_id)
    } else {
        Some(Vec::new())
    }
}

fn is_regular_blob(entry: &GitTreeEntry) -> bool {
    entry.entry_type == "blob" && (entry.mode == "100644" || entry.mode == "100755")
}

fn bound_pr_template_contents(output: &[u8]) -> Option<String> {
    const TEMPLATE_MAX_BYTES: usize = 8_000;
    if output.contains(&0) {
        return None;
    }
    if output.len() <= TEMPLATE_MAX_BYTES {
        let trimmed = String::from_utf8_lossy(output).trim().to_string();
        return (!trimmed.is_empty()).then_some(trimmed);
    }
    let mut end = TEMPLATE_MAX_BYTES;
    while end > 0 && !std::str::from_utf8(&output[..end]).is_ok() {
        end -= 1;
    }
    let truncated = String::from_utf8_lossy(&output[..end]).trim_end().to_string();
    if truncated.is_empty() {
        None
    } else {
        Some(format!("{truncated}\n\n[truncated]"))
    }
}

fn read_pr_template_blob(cwd: &str, entry: &GitTreeEntry) -> Option<String> {
    const BLOB_READ_MAX_BYTES: usize = 100_000;
    let output = git_bounded_output(
        cwd,
        &["cat-file", "blob", &entry.object_id],
        BLOB_READ_MAX_BYTES,
    )
    .ok()?;
    if !output.succeeded() {
        return None;
    }
    bound_pr_template_contents(output.stdout.as_bytes())
}

enum PrTemplateSelection {
    None,
    Ambiguous,
    Template(String),
}

fn select_pr_template(cwd: &str, candidates: Vec<&GitTreeEntry>) -> PrTemplateSelection {
    const TEMPLATE_CANDIDATE_MAX: usize = 16;
    if candidates.len() > TEMPLATE_CANDIDATE_MAX {
        return PrTemplateSelection::Ambiguous;
    }
    let mut selected = None::<String>;
    for entry in candidates {
        let Some(template) = read_pr_template_blob(cwd, entry) else {
            continue;
        };
        if selected.is_some() {
            return PrTemplateSelection::Ambiguous;
        }
        selected = Some(template);
    }
    match selected {
        Some(template) => PrTemplateSelection::Template(template),
        None => PrTemplateSelection::None,
    }
}

fn detect_pr_template(cwd: &str, treeish: &str) -> Option<String> {
    let root_tree_id = resolve_pr_template_tree_id(cwd, treeish)?;
    let root_entries = list_git_tree_entries(cwd, &root_tree_id)?;
    if root_entries.is_empty() {
        return None;
    }
    let github_entries = list_child_tree_entries(cwd, &root_entries, ".github")?;
    let docs_entries = list_child_tree_entries(cwd, &root_entries, "docs")?;
    let single_template = |entry: &&GitTreeEntry| {
        let normalized = entry.name.to_lowercase();
        normalized == "pull_request_template.md" || normalized == "pull_request_template.txt"
    };
    for entries in [&github_entries, &root_entries, &docs_entries] {
        let candidates = entries
            .iter()
            .filter(|entry| is_regular_blob(entry))
            .filter(single_template)
            .collect::<Vec<_>>();
        match select_pr_template(cwd, candidates) {
            PrTemplateSelection::Template(template) => return Some(template),
            PrTemplateSelection::Ambiguous => return None,
            PrTemplateSelection::None => {}
        }
    }

    let mut directory_candidates: Vec<GitTreeEntry> = Vec::new();
    for entries in [&github_entries, &root_entries, &docs_entries] {
        let directory_entries = list_child_tree_entries(cwd, entries, "PULL_REQUEST_TEMPLATE")?;
        directory_candidates.extend(
            directory_entries
                .into_iter()
                .filter(|entry| is_regular_blob(entry))
                .filter(|entry| {
                    let normalized = entry.name.to_lowercase();
                    normalized.ends_with(".md") || normalized.ends_with(".txt")
                }),
        );
    }
    match select_pr_template(cwd, directory_candidates.iter().collect()) {
        PrTemplateSelection::Template(template) => Some(template),
        PrTemplateSelection::Ambiguous | PrTemplateSelection::None => None,
    }
}

fn git_ref_exists(cwd: &str, reference: &str) -> bool {
    const GIT_REF_EXISTS_MAX_BYTES: usize = 256;
    let commitish = format!("{reference}^{{commit}}");
    git_bounded_output(
        cwd,
        &["rev-parse", "--verify", "--quiet", "--end-of-options", &commitish],
        GIT_REF_EXISTS_MAX_BYTES,
    )
    .map(|output| output.succeeded())
    .unwrap_or(false)
}

fn extract_branch_from_ref(reference: &str) -> String {
    let normalized = reference.trim();
    if let Some(without_prefix) = normalized.strip_prefix("refs/remotes/") {
        return without_prefix
            .split_once('/')
            .map(|(_, branch)| branch.trim().to_string())
            .unwrap_or_else(|| without_prefix.trim().to_string());
    }
    normalized
        .split_once('/')
        .map(|(_, branch)| branch.trim().to_string())
        .unwrap_or_else(|| normalized.to_string())
}

fn read_config_nullable(cwd: &str, key: &str) -> Option<String> {
    let output = git_default_read_output(cwd, &["config", "--get", key]).ok()?;
    if !output.succeeded() {
        return None;
    }
    let value = output.stdout.trim().to_string();
    (!value.is_empty()).then_some(value)
}

fn is_valid_github_repository_name_with_owner(repository: &str) -> bool {
    let normalized = repository.trim();
    let Some(separator) = normalized.find('/') else {
        return false;
    };
    if separator == 0 || normalized.rfind('/') != Some(separator) {
        return false;
    }
    let owner = &normalized[..separator];
    let name = &normalized[separator + 1..];
    if name.is_empty() || name.chars().count() > 100 || name == "." || name == ".." {
        return false;
    }
    let owner_valid = regex::Regex::new(r"^[A-Za-z0-9](?:[A-Za-z0-9-]{0,37}[A-Za-z0-9])?$")
        .map(|pattern| pattern.is_match(owner))
        .unwrap_or(false);
    let name_valid = regex::Regex::new(r"^[A-Za-z0-9._-]+$")
        .map(|pattern| pattern.is_match(name))
        .unwrap_or(false);
    owner_valid && name_valid
}

fn parse_github_repository_name_with_owner_from_remote_url(url: Option<&str>) -> Option<String> {
    let trimmed = url?.trim();
    if trimmed.is_empty() {
        return None;
    }
    let pattern = regex::Regex::new(
        r"(?i)^(?:git@github\.com:|ssh://git@github\.com/|https://github\.com/|git://github\.com/)([^/\s]+/[^/\s]+?)(?:\.git)?/?$",
    )
    .ok()?;
    let repository = pattern
        .captures(trimmed)
        .and_then(|captures| captures.get(1))
        .map(|capture| capture.as_str().trim().to_string())?;
    is_valid_github_repository_name_with_owner(&repository).then_some(repository)
}

fn parse_repository_owner_login(name_with_owner: Option<&str>) -> Option<String> {
    let trimmed = name_with_owner?.trim();
    if trimmed.is_empty() {
        return None;
    }
    let owner = trimmed.split('/').next()?.trim();
    (!owner.is_empty()).then(|| owner.to_string())
}

fn normalize_optional_string(value: Option<&str>) -> Option<String> {
    let trimmed = value?.trim();
    (!trimmed.is_empty()).then(|| trimmed.to_string())
}

fn normalize_repository_name(value: Option<&str>) -> Option<String> {
    normalize_optional_string(value).map(|value| value.to_lowercase())
}

fn normalize_owner_login(value: Option<&str>) -> Option<String> {
    normalize_optional_string(value).map(|value| value.to_lowercase())
}

fn parse_repository_name_from_pull_request_url(url: &str) -> Option<String> {
    let pattern = regex::Regex::new(
        r"(?i)^https://github\.com/([^/\s]+)/([^/\s]+)/pull/\d+(?:[/?#].*)?$",
    )
    .ok()?;
    let captures = pattern.captures(url.trim())?;
    let owner = captures.get(1)?.as_str().trim();
    let repository = captures.get(2)?.as_str().trim();
    let name_with_owner = format!("{owner}/{repository}");
    if !is_valid_github_repository_name_with_owner(&name_with_owner) {
        return None;
    }
    Some(repository.to_string())
}

#[derive(Clone, Debug)]
struct RemoteRepositoryContext {
    repository_name_with_owner: Option<String>,
    owner_login: Option<String>,
}


const STATUS_PULL_REQUEST_LOOKUP_CACHE_TTL_MS: u64 = 20_000;
const STATUS_PULL_REQUEST_LOOKUP_CACHE_CAPACITY: usize = 256;
const STATUS_PULL_REQUEST_LOOKUP_LIMIT: usize = 20;

#[derive(Clone)]
struct CachedStatusPrList {
    expires: std::time::Instant,
    values: Vec<Value>,
    generation: u64,
}

struct StatusPullRequestInFlight {
    generation: u64,
    completed: std::sync::Mutex<Option<Result<Vec<Value>, String>>>,
    condvar: std::sync::Condvar,
}

#[derive(Default)]
struct StatusPullRequestLookupState {
    entries: std::collections::HashMap<String, CachedStatusPrList>,
    order: std::collections::VecDeque<String>,
    generations: std::collections::HashMap<String, u64>,
    next_generation: u64,
    in_flight: std::collections::HashMap<String, std::sync::Arc<StatusPullRequestInFlight>>,
}

impl StatusPullRequestLookupState {
    fn generation_for(&mut self, key: &str) -> u64 {
        if let Some(generation) = self.generations.get(key) {
            return *generation;
        }
        self.next_generation += 1;
        let generation = self.next_generation;
        self.generations.insert(key.to_string(), generation);
        generation
    }

    fn remove_order_entry(&mut self, key: &str) {
        if let Some(position) = self.order.iter().position(|candidate| candidate == key) {
            self.order.remove(position);
        }
    }

    fn release_generation_if_unused(&mut self, key: &str, generation: u64) {
        if self.generations.get(key) != Some(&generation) {
            return;
        }
        if self
            .entries
            .get(key)
            .is_some_and(|cached| cached.generation == generation)
        {
            return;
        }
        let suffix = format!("\0{key}");
        if self.in_flight.iter().any(|(in_flight_key, entry)| {
            entry.generation == generation && in_flight_key.ends_with(&suffix)
        }) {
            return;
        }
        self.generations.remove(key);
    }

    fn delete_cached(&mut self, key: &str) {
        if let Some(cached) = self.entries.remove(key) {
            self.remove_order_entry(key);
            self.release_generation_if_unused(key, cached.generation);
        }
    }

    fn prune_for_insert(&mut self, now: std::time::Instant) {
        let expired: Vec<String> = self
            .entries
            .iter()
            .filter_map(|(candidate, cached)| (cached.expires <= now).then(|| candidate.clone()))
            .collect();
        for candidate in expired {
            self.delete_cached(&candidate);
        }
        while self.entries.len() >= STATUS_PULL_REQUEST_LOOKUP_CACHE_CAPACITY {
            let Some(oldest) = self.order.pop_front() else {
                break;
            };
            self.delete_cached(&oldest);
        }
    }

    fn read_cached(&mut self, key: &str) -> Option<Vec<Value>> {
        let now = std::time::Instant::now();
        let cached = self.entries.get(key)?.clone();
        if cached.expires <= now {
            self.delete_cached(key);
            return None;
        }
        if self.generations.get(key) != Some(&cached.generation) {
            return None;
        }
        self.remove_order_entry(key);
        self.order.push_back(key.to_string());
        Some(cached.values)
    }

    fn insert_cached(&mut self, key: &str, generation: u64, values: Vec<Value>) {
        let now = std::time::Instant::now();
        self.prune_for_insert(now);
        self.remove_order_entry(key);
        self.entries.insert(
            key.to_string(),
            CachedStatusPrList {
                expires: now + std::time::Duration::from_millis(STATUS_PULL_REQUEST_LOOKUP_CACHE_TTL_MS),
                values,
                generation,
            },
        );
        self.order.push_back(key.to_string());
    }
}

static STATUS_PR_LIST_LOOKUP_STATE: std::sync::LazyLock<
    std::sync::Mutex<StatusPullRequestLookupState>,
> = std::sync::LazyLock::new(|| std::sync::Mutex::new(StatusPullRequestLookupState::default()));

fn status_pr_list_key(cwd: &str, head_selector: &str, limit: usize) -> String {
    format!("{cwd}\0{head_selector}\0{limit}")
}

pub(crate) fn invalidate_status_pull_request_lookups() {
    if let Ok(mut state) = STATUS_PR_LIST_LOOKUP_STATE.lock() {
        state.entries.clear();
        state.order.clear();
        state.generations.clear();
    }
}

fn list_status_pull_requests(cwd: &str, head_selector: &str) -> Result<Vec<Value>, String> {
    let key = status_pr_list_key(cwd, head_selector, STATUS_PULL_REQUEST_LOOKUP_LIMIT);
    let (in_flight_key, in_flight, owner): (
        String,
        std::sync::Arc<StatusPullRequestInFlight>,
        bool,
    ) = {
        let mut state = STATUS_PR_LIST_LOOKUP_STATE
            .lock()
            .map_err(|_| "pull request lookup cache lock failed".to_string())?;
        if let Some(values) = state.read_cached(&key) {
            return Ok(values);
        }
        let generation = state.generation_for(&key);
        let in_flight_key = format!("{generation}\0{key}");
        if let Some(existing) = state.in_flight.get(&in_flight_key) {
            (in_flight_key, existing.clone(), false)
        } else {
            let created = std::sync::Arc::new(StatusPullRequestInFlight {
                generation,
                completed: std::sync::Mutex::new(None),
                condvar: std::sync::Condvar::new(),
            });
            state
                .in_flight
                .insert(in_flight_key.clone(), created.clone());
            (in_flight_key, created, true)
        }
    };

    if !owner {
        let mut completed = in_flight
            .completed
            .lock()
            .map_err(|_| "pull request lookup cache lock failed".to_string())?;
        while completed.is_none() {
            completed = in_flight
                .condvar
                .wait(completed)
                .map_err(|_| "pull request lookup cache lock failed".to_string())?;
        }
        return completed.clone().expect("completed pull request lookup");
    }

    let args = vec![
        "pr".to_string(),
        "list".to_string(),
        "--head".to_string(),
        head_selector.to_string(),
        "--state".to_string(),
        "all".to_string(),
        "--limit".to_string(),
        STATUS_PULL_REQUEST_LOOKUP_LIMIT.to_string(),
        "--json".to_string(),
        PULL_REQUEST_SUMMARY_JSON_FIELDS.to_string(),
    ];
    let result = crate::github_inbox::with_github_read(|| gh_json(&args, cwd)).and_then(|value| {
        value
            .as_array()
            .cloned()
            .ok_or_else(|| "GitHub CLI returned invalid PR list JSON.".to_string())
    });
    {
        let mut state = STATUS_PR_LIST_LOOKUP_STATE
            .lock()
            .map_err(|_| "pull request lookup cache lock failed".to_string())?;
        if state
            .in_flight
            .get(&in_flight_key)
            .is_some_and(|existing| std::sync::Arc::ptr_eq(existing, &in_flight))
        {
            state.in_flight.remove(&in_flight_key);
        }
        let publish = result.is_ok() && state.generations.get(&key) == Some(&in_flight.generation);
        if let (true, Ok(values)) = (publish, &result) {
            state.insert_cached(&key, in_flight.generation, values.clone());
        } else {
            state.release_generation_if_unused(&key, in_flight.generation);
        }
    }
    {
        let mut completed = in_flight
            .completed
            .lock()
            .map_err(|_| "pull request lookup cache lock failed".to_string())?;
        *completed = Some(result.clone());
        in_flight.condvar.notify_all();
    }
    result
}

fn pull_request_updated_at_millis(value: &Value) -> i64 {
    value
        .get("updatedAt")
        .and_then(Value::as_str)
        .and_then(|updated| chrono::DateTime::parse_from_rfc3339(updated).ok())
        .map(|updated| updated.timestamp_millis())
        .unwrap_or(0)
}

/// Latest upstream-style pull request for a branch, or `None` when lookup fails.
pub(crate) fn status_pull_request_for_branch(
    cwd: &str,
    branch: &str,
    upstream_ref: Option<&str>,
) -> Option<Value> {
    let head_context = resolve_branch_head_context(cwd, branch, upstream_ref);
    let mut parsed_by_number: std::collections::HashMap<i64, Value> = std::collections::HashMap::new();
    for head_selector in &head_context.head_selectors {
        let entries = list_status_pull_requests(cwd, head_selector).ok()?;
        let inferred = infer_head_remote_info_from_selector(head_selector, &head_context);
        for entry in entries {
            let Some(candidate) = PullRequestCandidate::from_value(&entry)
                .map(|candidate| with_inferred_head_remote_info(candidate, &inferred))
            else {
                continue;
            };
            if matches_branch_head_context(&candidate, &head_context) {
                parsed_by_number.insert(candidate.number, entry);
            }
        }
    }
    let mut parsed: Vec<Value> = parsed_by_number.into_values().collect();
    parsed.sort_by(|left, right| {
        pull_request_updated_at_millis(right).cmp(&pull_request_updated_at_millis(left))
    });
    let normalized: Vec<Value> = parsed
        .iter()
        .map(|raw| normalize_pr_summary(raw).0)
        .collect();
    if let Some(open) = normalized
        .iter()
        .find(|value| value.get("state").and_then(Value::as_str) == Some("open"))
    {
        return Some(open.clone());
    }
    normalized.into_iter().next()
}

fn resolve_remote_repository_context(cwd: &str, remote_name: Option<&str>) -> RemoteRepositoryContext {
    let Some(remote_name) = remote_name else {
        return RemoteRepositoryContext {
            repository_name_with_owner: None,
            owner_login: None,
        };
    };
    let key = format!("remote.{remote_name}.url");
    let remote_url = read_config_nullable(cwd, &key);
    let repository_name_with_owner =
        parse_github_repository_name_with_owner_from_remote_url(remote_url.as_deref());
    let owner_login = parse_repository_owner_login(repository_name_with_owner.as_deref());
    RemoteRepositoryContext {
        repository_name_with_owner,
        owner_login,
    }
}

#[derive(Clone, Debug)]
struct BranchHeadContext {
    local_branch: String,
    head_branch: String,
    head_selectors: Vec<String>,
    preferred_head_selector: String,
    remote_name: Option<String>,
    head_repository_name_with_owner: Option<String>,
    head_repository_owner_login: Option<String>,
    is_cross_repository: bool,
}

fn append_unique(values: &mut Vec<String>, next: Option<String>) {
    if let Some(next) = next {
        let trimmed = next.trim();
        if !trimmed.is_empty() && !values.iter().any(|value| value == trimmed) {
            values.push(trimmed.to_string());
        }
    }
}

fn resolve_branch_head_context(
    cwd: &str,
    local_branch: &str,
    upstream_ref: Option<&str>,
) -> BranchHeadContext {
    let remote_name = read_config_nullable(cwd, &format!("branch.{local_branch}.remote"));
    let head_branch_from_upstream = upstream_ref.map(extract_branch_from_ref).unwrap_or_default();
    let head_branch = if head_branch_from_upstream.is_empty() {
        local_branch.to_string()
    } else {
        head_branch_from_upstream
    };
    let remote_repository = resolve_remote_repository_context(cwd, remote_name.as_deref());
    let origin_repository = resolve_remote_repository_context(cwd, Some("origin"));
    let is_cross_repository = match (
        remote_repository.repository_name_with_owner.as_ref(),
        origin_repository.repository_name_with_owner.as_ref(),
    ) {
        (Some(remote), Some(origin)) => !remote.eq_ignore_ascii_case(origin),
        _ => {
            remote_name.as_deref().is_some_and(|name| name != "origin")
                && remote_repository.repository_name_with_owner.is_some()
        }
    };
    let owner_head_selector = remote_repository
        .owner_login
        .as_ref()
        .filter(|_| !head_branch.is_empty())
        .map(|owner| format!("{owner}:{head_branch}"));
    let remote_alias_head_selector = remote_name
        .as_ref()
        .filter(|_| !head_branch.is_empty())
        .map(|remote| format!("{remote}:{head_branch}"));
    let should_probe_remote_owned_selectors = remote_name.is_some();

    let mut head_selectors = Vec::new();
    if is_cross_repository && should_probe_remote_owned_selectors {
        append_unique(&mut head_selectors, owner_head_selector.clone());
        append_unique(
            &mut head_selectors,
            remote_alias_head_selector
                .clone()
                .filter(|selector| Some(selector) != owner_head_selector.as_ref()),
        );
        append_unique(&mut head_selectors, Some(head_branch.clone()));
    }
    append_unique(&mut head_selectors, Some(local_branch.to_string()));
    if !is_cross_repository {
        append_unique(
            &mut head_selectors,
            (head_branch != local_branch).then(|| head_branch.clone()),
        );
    }
    if !is_cross_repository && should_probe_remote_owned_selectors {
        append_unique(&mut head_selectors, owner_head_selector.clone());
        append_unique(
            &mut head_selectors,
            remote_alias_head_selector
                .clone()
                .filter(|selector| Some(selector) != owner_head_selector.as_ref()),
        );
    }

    let preferred_head_selector = if is_cross_repository {
        owner_head_selector.unwrap_or_else(|| head_branch.clone())
    } else {
        head_branch.clone()
    };
    BranchHeadContext {
        local_branch: local_branch.to_string(),
        head_branch,
        head_selectors,
        preferred_head_selector,
        remote_name,
        head_repository_name_with_owner: remote_repository.repository_name_with_owner,
        head_repository_owner_login: remote_repository.owner_login,
        is_cross_repository,
    }
}

#[derive(Clone, Debug)]
struct PullRequestCandidate {
    number: i64,
    title: String,
    url: String,
    base_ref_name: String,
    head_ref_name: String,
    state: String,
    is_cross_repository: Option<bool>,
    head_repository_name_with_owner: Option<String>,
    head_repository_owner_login: Option<String>,
}

fn nonempty_string(value: Option<&Value>) -> Option<String> {
    value
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .map(str::to_string)
}

impl PullRequestCandidate {
    fn from_value(value: &Value) -> Option<Self> {
        let number = value.get("number").and_then(Value::as_i64).filter(|n| *n > 0)?;
        let title = nonempty_string(value.get("title"))?;
        let url = nonempty_string(value.get("url"))?;
        let base_ref_name = nonempty_string(value.get("baseRefName"))?;
        let head_ref_name = nonempty_string(value.get("headRefName"))?;
        let merged_at = value
            .get("mergedAt")
            .and_then(Value::as_str)
            .map(str::trim)
            .unwrap_or("");
        let raw_state = value.get("state").and_then(Value::as_str).unwrap_or("");
        let state = if !merged_at.is_empty() || raw_state == "MERGED" {
            "merged"
        } else if raw_state == "CLOSED" {
            "closed"
        } else {
            "open"
        }
        .to_string();
        let head_repository_name_with_owner = value
            .get("headRepository")
            .and_then(|repository| repository.get("nameWithOwner"))
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|name| !name.is_empty())
            .map(str::to_string);
        let mut head_repository_owner_login = value
            .get("headRepositoryOwner")
            .and_then(|owner| owner.get("login"))
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|name| !name.is_empty())
            .map(str::to_string);
        if head_repository_owner_login.is_none() {
            head_repository_owner_login =
                parse_repository_owner_login(head_repository_name_with_owner.as_deref());
        }
        Some(Self {
            number,
            title,
            url,
            base_ref_name,
            head_ref_name,
            state,
            is_cross_repository: value.get("isCrossRepository").and_then(Value::as_bool),
            head_repository_name_with_owner,
            head_repository_owner_login,
        })
    }

    fn head_repository_name(&self) -> Option<String> {
        if let Some(explicit) = normalize_optional_string(self.head_repository_name_with_owner.as_deref()) {
            return Some(explicit);
        }
        if self.is_cross_repository != Some(true) {
            return None;
        }
        let owner = normalize_optional_string(self.head_repository_owner_login.as_deref())?;
        let repository = parse_repository_name_from_pull_request_url(&self.url)?;
        Some(format!("{owner}/{repository}"))
    }
}

#[derive(Clone, Debug, Default)]
struct InferredHeadRemoteInfo {
    is_cross_repository: Option<bool>,
    head_repository_name_with_owner: Option<String>,
    head_repository_owner_login: Option<String>,
}

fn infer_head_remote_info_from_selector(
    head_selector: &str,
    head_context: &BranchHeadContext,
) -> InferredHeadRemoteInfo {
    if let Some(separator) = head_selector.find(':') {
        if separator > 0 && separator < head_selector.len() - 1 {
            let prefix = &head_selector[..separator];
            if Some(prefix) == head_context.remote_name.as_deref() {
                return InferredHeadRemoteInfo {
                    is_cross_repository: Some(head_context.is_cross_repository),
                    head_repository_name_with_owner: head_context
                        .head_repository_name_with_owner
                        .clone(),
                    head_repository_owner_login: head_context.head_repository_owner_login.clone(),
                };
            }
            return InferredHeadRemoteInfo {
                is_cross_repository: Some(true),
                head_repository_name_with_owner: None,
                head_repository_owner_login: Some(prefix.to_string()),
            };
        }
    }
    if head_context.is_cross_repository && head_selector == head_context.head_branch {
        return InferredHeadRemoteInfo {
            is_cross_repository: Some(true),
            head_repository_name_with_owner: head_context.head_repository_name_with_owner.clone(),
            head_repository_owner_login: head_context.head_repository_owner_login.clone(),
        };
    }
    InferredHeadRemoteInfo::default()
}

fn with_inferred_head_remote_info(
    mut candidate: PullRequestCandidate,
    inferred: &InferredHeadRemoteInfo,
) -> PullRequestCandidate {
    let reported = candidate.is_cross_repository.is_some()
        || candidate.head_repository_name_with_owner.is_some()
        || candidate.head_repository_owner_login.is_some();
    if reported {
        return candidate;
    }
    candidate.is_cross_repository = inferred.is_cross_repository;
    candidate.head_repository_name_with_owner = inferred.head_repository_name_with_owner.clone();
    candidate.head_repository_owner_login = inferred.head_repository_owner_login.clone();
    candidate
}

fn matches_branch_head_context(
    candidate: &PullRequestCandidate,
    head_context: &BranchHeadContext,
) -> bool {
    if candidate.head_ref_name != head_context.head_branch {
        return false;
    }
    let expected_repository = normalize_repository_name(
        head_context.head_repository_name_with_owner.as_deref(),
    );
    let expected_owner = normalize_owner_login(head_context.head_repository_owner_login.as_deref())
        .or_else(|| parse_repository_owner_login(expected_repository.as_deref()).map(|v| v.to_lowercase()));
    let candidate_repository = normalize_repository_name(candidate.head_repository_name().as_deref());
    let candidate_owner = normalize_owner_login(candidate.head_repository_owner_login.as_deref())
        .or_else(|| parse_repository_owner_login(candidate_repository.as_deref()).map(|v| v.to_lowercase()));

    if head_context.is_cross_repository {
        if candidate.is_cross_repository == Some(false) {
            return false;
        }
        if (expected_repository.is_some() || expected_owner.is_some())
            && candidate_repository.is_none()
            && candidate_owner.is_none()
        {
            return false;
        }
        if let (Some(expected), Some(actual)) = (&expected_repository, &candidate_repository) {
            if expected != actual {
                return false;
            }
        }
        if let (Some(expected), Some(actual)) = (&expected_owner, &candidate_owner) {
            if expected != actual {
                return false;
            }
        }
        return true;
    }

    if candidate.is_cross_repository == Some(true) {
        return false;
    }
    if let (Some(expected), Some(actual)) = (&expected_repository, &candidate_repository) {
        if expected != actual {
            return false;
        }
    }
    if let (Some(expected), Some(actual)) = (&expected_owner, &candidate_owner) {
        if expected != actual {
            return false;
        }
    }
    true
}

const PULL_REQUEST_SUMMARY_JSON_FIELDS: &str = "number,title,url,baseRefName,headRefName,state,mergedAt,isDraft,mergeable,additions,deletions,changedFiles,isCrossRepository,headRepository,headRepositoryOwner,updatedAt";

fn find_open_pr(cwd: &str, head_context: &BranchHeadContext) -> Result<Option<PullRequestCandidate>, WsErr> {
    for head_selector in &head_context.head_selectors {
        let listed = gh_json(
            &[
                "pr".to_string(),
                "list".to_string(),
                "--head".to_string(),
                head_selector.clone(),
                "--state".to_string(),
                "open".to_string(),
                "--limit".to_string(),
                "10".to_string(),
                "--json".to_string(),
                PULL_REQUEST_SUMMARY_JSON_FIELDS.to_string(),
            ],
            cwd,
        )
        .map_err(gh_err)?;
        let inferred = infer_head_remote_info_from_selector(head_selector, head_context);
        for entry in listed.as_array().cloned().unwrap_or_default() {
            let Some(candidate) = PullRequestCandidate::from_value(&entry)
                .map(|candidate| with_inferred_head_remote_info(candidate, &inferred))
            else {
                continue;
            };
            if matches_branch_head_context(&candidate, head_context) {
                return Ok(Some(candidate));
            }
        }
    }
    Ok(None)
}

fn get_pull_request(cwd: &str, reference: &str) -> Result<Option<PullRequestCandidate>, WsErr> {
    let value = gh_json(
        &[
            "pr".to_string(),
            "view".to_string(),
            reference.to_string(),
            "--json".to_string(),
            PULL_REQUEST_SUMMARY_JSON_FIELDS.to_string(),
        ],
        cwd,
    )
    .map_err(gh_err)?;
    Ok(PullRequestCandidate::from_value(&value))
}

fn extract_pull_request_url_from_error(message: &str) -> Option<String> {
    let pattern = regex::Regex::new(r"(?i)https://github\.com/[^\s)]+\/pull/\d+").ok()?;
    pattern.find(message).map(|found| found.as_str().to_string())
}

fn is_pull_request_already_exists_error(message: &str) -> bool {
    let lowercase = message.to_lowercase();
    lowercase.contains("pull request")
        && lowercase.contains("branch")
        && lowercase.contains("already exists")
}

fn resolve_already_existing_pull_request(
    cwd: &str,
    message: &str,
    head_context: &BranchHeadContext,
) -> Result<Option<PullRequestCandidate>, WsErr> {
    if let Some(url) = extract_pull_request_url_from_error(message) {
        if let Ok(Some(candidate)) = get_pull_request(cwd, &url) {
            if candidate.state == "open" && matches_branch_head_context(&candidate, head_context) {
                return Ok(Some(candidate));
            }
        }
    }
    find_open_pr(cwd, head_context)
}

fn combine_process_messages(stdout: &str, stderr: &str) -> String {
    [stdout.trim(), stderr.trim()]
        .into_iter()
        .filter(|part| !part.is_empty())
        .collect::<Vec<_>>()
        .join("\n")
}

fn github_default_branch(cwd: &str) -> Option<String> {
    let output = gh_run(
        &[
            "repo".to_string(),
            "view".to_string(),
            "--json".to_string(),
            "defaultBranchRef".to_string(),
            "--jq".to_string(),
            ".defaultBranchRef.name".to_string(),
        ],
        cwd,
    )
    .ok()?;
    if output.code != 0 {
        return None;
    }
    let branch = output.stdout.trim();
    (!branch.is_empty()).then(|| branch.to_string())
}

fn resolve_pr_base_branch(
    cwd: &str,
    local_branch: &str,
    upstream_ref: Option<&str>,
    is_cross_repository: bool,
) -> String {
    let configured_key = format!("branch.{local_branch}.gh-merge-base");
    if let Ok(configured) = stdout(cwd, &["config", "--get", &configured_key], "git config") {
        let configured = configured.trim();
        if !configured.is_empty() {
            return configured.to_string();
        }
    }
    if !is_cross_repository {
        if let Some(upstream) = upstream_ref {
            let upstream_branch = extract_branch_from_ref(upstream);
            if !upstream_branch.is_empty() && upstream_branch != local_branch {
                return upstream_branch;
            }
        }
    }
    github_default_branch(cwd).unwrap_or_else(|| "main".to_string())
}

fn generate_pr_content(
    cwd: &str,
    base_branch: &str,
    head_branch: &str,
    template_remote_name: Option<&str>,
    payload: &Value,
) -> Result<(String, String), WsErr> {
    let (commit_summary, diff_summary, diff_patch) = read_range_context(cwd, base_branch)?;
    let remote_base = template_remote_name
        .map(|remote| format!("refs/remotes/{remote}/{base_branch}"));
    let template_treeish = if remote_base
        .as_deref()
        .is_some_and(|reference| git_ref_exists(cwd, reference))
    {
        remote_base.unwrap()
    } else {
        base_branch.to_string()
    };
    let template = detect_pr_template(cwd, &template_treeish);
    let prompt = crate::textgen::build_pr_content_prompt(
        base_branch,
        head_branch,
        &commit_summary,
        &diff_summary,
        &diff_patch,
        template.as_deref(),
        Some(&repository_writing_preferences(cwd)),
    );
    let schema = json!({
        "type": "object",
        "properties": {
            "title": {"type": "string"},
            "body": {"type": "string"},
        },
        "required": ["title", "body"],
    });
    let generated = crate::git_action_registry::with_generation(
        payload["actionId"].as_str().unwrap_or_default(),
        "pr",
        "Generating PR content...",
        |cancel| crate::textgen::generate_json(&prompt, &schema, payload, Some(cancel)),
    ).ok_or_else(|| err("Generation cancelled."))?
        .map_err(|error| err(format!("PR content generation: {}", error.0)))?;
    if !generated.get("title").is_some_and(Value::is_string)
        || !generated.get("body").is_some_and(Value::is_string)
    {
        return Err(err(
            "PR content generation returned invalid structured output.",
        ));
    }
    let title = generated
        .get("title")
        .and_then(Value::as_str)
        .map(crate::textgen::sanitize_pr_title)
        .unwrap_or_else(|| "Update project changes".to_string());
    let body = generated
        .get("body")
        .and_then(Value::as_str)
        .unwrap_or("")
        .trim()
        .to_string();
    Ok((title, body))
}

fn sanitize_progress_text(value: &str) -> Option<String> {
    let trimmed = value.trim();
    if trimmed.is_empty() {
        return None;
    }
    if trimmed.encode_utf16().count() <= 500 {
        return Some(trimmed.to_string());
    }
    let mut units = 0usize;
    let mut end = 0usize;
    for (index, ch) in trimmed.char_indices() {
        let width = ch.len_utf16();
        if units + width > 500 {
            break;
        }
        units += width;
        end = index + ch.len_utf8();
    }
    Some(trimmed[..end].trim_end().to_string())
}

fn trace2_child_key(record: &Value) -> Option<String> {
    if let Some(child_id) = record.get("child_id") {
        if let Some(number) = child_id.as_i64() {
            return Some(number.to_string());
        }
        if let Some(text) = child_id.as_str() {
            return Some(text.to_string());
        }
    }
    record
        .get("hook_name")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|name| !name.is_empty())
        .map(str::to_string)
}

struct Trace2Tail {
    processed_bytes: usize,
    remainder: Vec<u8>,
}

fn handle_trace2_hook_line(
    line: &str,
    hook_starts: &mut std::collections::HashMap<String, (String, std::time::Instant)>,
    current_hook: &mut Option<String>,
    emit: &mut dyn FnMut(&str, serde_json::Map<String, Value>),
) {
    let trimmed = line.trim();
    if trimmed.is_empty() {
        return;
    }
    let Ok(record) = serde_json::from_str::<Value>(trimmed) else {
        return;
    };
    if record.get("child_class").and_then(Value::as_str) != Some("hook") {
        return;
    }
    let Some(child_key) = trace2_child_key(&record) else {
        return;
    };
    let hook_name = record
        .get("hook_name")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|name| !name.is_empty())
        .map(str::to_string)
        .or_else(|| hook_starts.get(&child_key).map(|(name, _)| name.clone()));
    let Some(hook_name) = hook_name.filter(|name| !name.is_empty()) else {
        return;
    };
    match record.get("event").and_then(Value::as_str) {
        Some("child_start") => {
            hook_starts.insert(child_key, (hook_name.clone(), std::time::Instant::now()));
            *current_hook = Some(hook_name.clone());
            let mut event = serde_json::Map::new();
            event.insert("hookName".into(), json!(hook_name));
            emit("hook_started", event);
        }
        Some("child_exit") => {
            let started = hook_starts.remove(&child_key);
            let resolved_name = started
                .as_ref()
                .map(|(name, _)| name.clone())
                .unwrap_or(hook_name);
            if current_hook.as_deref() == Some(resolved_name.as_str()) {
                *current_hook = None;
            }
            let exit_code = record
                .get("code")
                .and_then(Value::as_i64)
                .map(|value| json!(value))
                .unwrap_or(Value::Null);
            let duration_ms = started
                .map(|(_, started_at)| json!(started_at.elapsed().as_millis() as u64))
                .unwrap_or(Value::Null);
            let mut event = serde_json::Map::new();
            event.insert("hookName".into(), json!(resolved_name));
            event.insert("exitCode".into(), exit_code);
            event.insert("durationMs".into(), duration_ms);
            emit("hook_finished", event);
        }
        _ => {}
    }
}

fn read_trace2_delta(
    path: &Path,
    tail: &mut Trace2Tail,
    final_flush: bool,
    hook_starts: &mut std::collections::HashMap<String, (String, std::time::Instant)>,
    current_hook: &mut Option<String>,
    emit: &mut dyn FnMut(&str, serde_json::Map<String, Value>),
) {
    let Ok(bytes) = std::fs::read(path) else {
        return;
    };
    if bytes.len() < tail.processed_bytes {
        tail.processed_bytes = 0;
        tail.remainder.clear();
    }
    if bytes.len() > tail.processed_bytes {
        tail.remainder
            .extend_from_slice(&bytes[tail.processed_bytes..]);
        tail.processed_bytes = bytes.len();
    }
    if tail.remainder.is_empty() {
        return;
    }
    let mut complete_len = 0usize;
    for (index, byte) in tail.remainder.iter().enumerate() {
        if *byte == b'\n' {
            complete_len = index + 1;
        }
    }
    let take_len = if final_flush { tail.remainder.len() } else { complete_len };
    if take_len == 0 {
        return;
    }
    let complete = tail.remainder[..take_len].to_vec();
    tail.remainder.drain(..take_len);
    for line in String::from_utf8_lossy(&complete).lines() {
        handle_trace2_hook_line(line, hook_starts, current_hook, emit);
    }
}

fn run_git_commit_with_progress(
    cwd: &str,
    args: &[String],
    emit: &mut dyn FnMut(&str, serde_json::Map<String, Value>),
) -> Result<(), WsErr> {
    let _admission = crate::git_command_admission::acquire(
        "GitCore.runCommitWithProgress",
        cwd,
        args,
        true,
    )?;
    use std::io::BufRead;
    use std::process::Stdio;
    use std::sync::mpsc;

    let trace_path = std::env::temp_dir().join(format!(
        "synara-git-trace2-{}-{}.json",
        std::process::id(),
        uuid_short()
    ));
    std::fs::write(&trace_path, []).map_err(|error| {
        err(format!(
            "Failed to initialize git trace file: {error}"
        ))
    })?;
    let result = (|| {
        let mut command = Command::new("git");
        command
            .arg("-C")
            .arg(cwd)
            .args(args)
            .env("GIT_TRACE2_EVENT", &trace_path)
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        let mut child = command
            .spawn()
            .map_err(|error| err(format!("failed to spawn git: {error}")))?;
        let (sender, receiver) = mpsc::channel::<(&'static str, String)>();
        let mut spawn_reader = |stream: &'static str, pipe: Option<std::process::ChildStdout>, sender: mpsc::Sender<(&'static str, String)>| {
            std::thread::spawn(move || {
                if let Some(pipe) = pipe {
                    for line in std::io::BufReader::new(pipe).lines() {
                        if sender.send((stream, line.unwrap_or_default())).is_err() {
                            break;
                        }
                    }
                }
            })
        };
        let stdout_reader = spawn_reader("stdout", child.stdout.take(), sender.clone());
        let stderr_sender = sender.clone();
        let stderr_pipe = child.stderr.take();
        drop(sender);
        let stderr_reader = std::thread::spawn(move || {
            if let Some(pipe) = stderr_pipe {
                for line in std::io::BufReader::new(pipe).lines() {
                    if stderr_sender.send(("stderr", line.unwrap_or_default())).is_err() {
                        break;
                    }
                }
            }
        });

        let mut tail = Trace2Tail {
            processed_bytes: 0,
            remainder: Vec::new(),
        };
        let mut hook_starts = std::collections::HashMap::new();
        let mut current_hook: Option<String> = None;
        let mut stdout_text = String::new();
        let mut stderr_text = String::new();
        loop {
            read_trace2_delta(
                &trace_path,
                &mut tail,
                false,
                &mut hook_starts,
                &mut current_hook,
                emit,
            );
            match receiver.recv_timeout(std::time::Duration::from_millis(20)) {
                Ok((stream, line)) => {
                    if stream == "stdout" {
                        stdout_text.push_str(&line);
                        stdout_text.push('\n');
                    } else {
                        stderr_text.push_str(&line);
                        stderr_text.push('\n');
                    }
                    if let Some(text) = sanitize_progress_text(&line) {
                        let mut event = serde_json::Map::new();
                        event.insert(
                            "hookName".into(),
                            current_hook.as_deref().map(|name| json!(name)).unwrap_or(Value::Null),
                        );
                        event.insert("stream".into(), json!(stream));
                        event.insert("text".into(), json!(text));
                        emit("hook_output", event);
                    }
                }
                Err(mpsc::RecvTimeoutError::Timeout) => {}
                Err(mpsc::RecvTimeoutError::Disconnected) => break,
            }
        }
        let status = child
            .wait()
            .map_err(|error| err(format!("failed to wait for git: {error}")))?;
        let _ = stdout_reader.join();
        let _ = stderr_reader.join();
        read_trace2_delta(
            &trace_path,
            &mut tail,
            true,
            &mut hook_starts,
            &mut current_hook,
            emit,
        );
        if let Some(hook_name) = current_hook.take() {
            let mut event = serde_json::Map::new();
            event.insert("hookName".into(), json!(hook_name));
            event.insert("exitCode".into(), json!(0));
            event.insert("durationMs".into(), Value::Null);
            emit("hook_finished", event);
        }
        if status.success() {
            Ok(())
        } else {
            let message = if stderr_text.trim().is_empty() {
                stdout_text.trim().to_string()
            } else {
                stderr_text.trim().to_string()
            };
            Err(err(if message.is_empty() {
                format!("git commit failed with exit code {:?}", status.code())
            } else {
                summarize_error(&message)
            }))
        }
    })();
    let _ = std::fs::remove_file(&trace_path);
    result
}

const PULL_REQUEST_ATTRIBUTION_FOOTER: &str =
    "Created with [Synara](https://www.trysynara.com/)";

fn append_pull_request_attribution(body: &str) -> String {
    static FOOTER_PATTERN: std::sync::LazyLock<regex::Regex> = std::sync::LazyLock::new(|| {
        regex::Regex::new(
            r"(?i)^created with (?:synara|\[synara\]\(https?://(?:www\.)?trysynara\.com/?\))$",
        )
        .unwrap()
    });
    if body
        .lines()
        .any(|line| FOOTER_PATTERN.is_match(line.trim()))
    {
        return body.to_string();
    }
    let trimmed = body.trim_end();
    if trimmed.is_empty() {
        PULL_REQUEST_ATTRIBUTION_FOOTER.to_string()
    } else {
        format!("{trimmed}\n\n{PULL_REQUEST_ATTRIBUTION_FOOTER}")
    }
}

fn git_attribution_enabled() -> bool {
    crate::server_settings::current()
        .get("gitAttributionEnabled")
        .and_then(Value::as_bool)
        .unwrap_or(true)
}

#[derive(Clone, Debug, PartialEq, Eq)]
struct GitActionStatus {
    branch: Option<String>,
    upstream_ref: Option<String>,
    ahead_count: i64,
    behind_count: i64,
    has_working_tree_changes: bool,
}

impl GitActionStatus {
    fn has_upstream(&self) -> bool {
        self.upstream_ref.is_some()
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
struct CurrentUpstream {
    upstream_ref: String,
    remote_name: String,
    upstream_branch: String,
}

fn git_success_with_timeout(cwd: &str, args: &[&str], timeout: std::time::Duration) -> bool {
    git_read_output_with_timeout(cwd, args, timeout)
        .map(|output| output.succeeded())
        .unwrap_or(false)
}

fn git_success(cwd: &str, args: &[&str]) -> bool {
    git_default_read_output(cwd, args)
        .map(|output| output.succeeded())
        .unwrap_or(false)
}

fn git_stdout_lossy(cwd: &str, args: &[&str]) -> Option<String> {
    let output = git_default_read_output(cwd, args).ok()?;
    output.succeeded().then_some(output.stdout)
}

fn git_mutation(cwd: &str, args: &[&str], fallback: &str) -> Result<(), WsErr> {
    let output = git_mutation_output(cwd, args)
        .map_err(|e| err(format!("failed to spawn git: {}", e.0)))?;
    if output.succeeded() {
        return Ok(());
    }
    let message = output.stderr.trim();
    Err(err(if message.is_empty() {
        fallback.to_string()
    } else {
        summarize_error(message)
    }))
}

fn parse_remote_names(output: &str) -> Vec<String> {
    let mut names = output
        .lines()
        .map(str::trim)
        .filter(|line| !line.is_empty())
        .map(str::to_string)
        .collect::<Vec<_>>();
    names.sort_by(|left, right| right.len().cmp(&left.len()));
    names.reverse();
    names
}

fn prioritize_remote_names(remote_names: &[String]) -> Vec<String> {
    if !remote_names.iter().any(|name| name == "origin") {
        return remote_names.to_vec();
    }
    let mut prioritized = vec!["origin".to_string()];
    prioritized.extend(
        remote_names
            .iter()
            .filter(|name| name.as_str() != "origin")
            .cloned(),
    );
    prioritized
}

fn list_remote_names(cwd: &str) -> Vec<String> {
    git_default_read_output(cwd, &["remote"])
        .map(|output| parse_remote_names(&output.stdout))
        .unwrap_or_default()
}

fn branch_exists(cwd: &str, branch: &str) -> bool {
    git_success_with_timeout(
        cwd,
        &["show-ref", "--verify", "--quiet", &format!("refs/heads/{branch}")],
        std::time::Duration::from_secs(5),
    )
}

fn remote_branch_exists(cwd: &str, remote_name: &str, branch: &str) -> bool {
    git_success(
        cwd,
        &[
            "show-ref",
            "--verify",
            "--quiet",
            &format!("refs/remotes/{remote_name}/{branch}"),
        ],
    )
}

fn resolve_default_branch_name(cwd: &str, remote_name: &str) -> Option<String> {
    let reference = format!("refs/remotes/{remote_name}/HEAD");
    let output = git_stdout_lossy(cwd, &["symbolic-ref", &reference])?;
    output
        .trim()
        .strip_prefix(&format!("refs/remotes/{remote_name}/"))
        .map(str::trim)
        .filter(|branch| !branch.is_empty())
        .map(str::to_string)
}

pub(crate) fn resolve_base_branch_for_no_upstream(cwd: &str, branch: &str) -> Option<String> {
    let configured = read_config_nullable(cwd, &format!("branch.{branch}.gh-merge-base"));
    let primary_remote = primary_remote_name(cwd).ok();
    let default_branch = primary_remote
        .as_deref()
        .and_then(|remote| resolve_default_branch_name(cwd, remote));
    let mut candidates = Vec::new();
    if let Some(configured) = configured.filter(|value| !value.trim().is_empty()) {
        candidates.push(configured);
    }
    if let Some(default_branch) = default_branch {
        candidates.push(default_branch);
    }
    candidates.push("main".to_string());
    candidates.push("master".to_string());

    for candidate in candidates {
        let remote_prefix = primary_remote
            .as_deref()
            .filter(|remote| *remote != "origin")
            .map(|remote| format!("{remote}/"));
        let normalized = if let Some(stripped) = candidate.strip_prefix("origin/") {
            stripped.to_string()
        } else if let Some(prefix) = remote_prefix.as_deref().and_then(|prefix| candidate.strip_prefix(prefix)) {
            prefix.to_string()
        } else {
            candidate.clone()
        };
        if normalized.is_empty() || normalized == branch {
            continue;
        }
        if branch_exists(cwd, &normalized) {
            return Some(normalized);
        }
        if let Some(remote) = primary_remote.as_deref() {
            if remote_branch_exists(cwd, remote, &normalized) {
                return Some(format!("{remote}/{normalized}"));
            }
        }
    }
    None
}

pub(crate) fn compute_ahead_count_against_base(cwd: &str, branch: &str) -> i64 {
    let Some(base_branch) = resolve_base_branch_for_no_upstream(cwd, branch) else {
        return 0;
    };
    git_stdout_lossy(cwd, &["rev-list", "--count", &format!("{base_branch}..HEAD")])
        .and_then(|output| output.trim().parse::<i64>().ok())
        .map(|count| count.max(0))
        .unwrap_or(0)
}

fn resolve_current_upstream(cwd: &str) -> Option<CurrentUpstream> {
    let output = git_stdout_lossy(
        cwd,
        &["rev-parse", "--abbrev-ref", "--symbolic-full-name", "@{upstream}"],
    )?;
    let upstream_ref = output.trim();
    if upstream_ref.is_empty() || upstream_ref == "@{upstream}" {
        return None;
    }
    let (remote_name, upstream_branch) = upstream_ref.split_once('/')?;
    if remote_name.is_empty() || upstream_branch.is_empty() {
        return None;
    }
    Some(CurrentUpstream {
        upstream_ref: upstream_ref.to_string(),
        remote_name: remote_name.to_string(),
        upstream_branch: upstream_branch.to_string(),
    })
}

fn read_action_status(cwd: &str) -> Result<GitActionStatus, WsErr> {
    crate::git_domain::schedule_status_upstream_refresh(cwd);
    let output = git_default_read_output(
        cwd,
        &["status", "--porcelain=2", "--branch", "-z"],
    )?;
    if !output.succeeded() {
        let stderr = output.stderr;
        return Err(err(format!(
            "git status: {}",
            stderr.trim().lines().next().unwrap_or("git failed")
        )));
    }
    let parsed = crate::git_domain::parse_git_status_porcelain(&output.stdout);
    let ahead_count = if parsed.upstream_ref.is_none() {
        parsed
            .branch
            .as_deref()
            .map(|branch| compute_ahead_count_against_base(cwd, branch))
            .unwrap_or(0)
    } else {
        parsed.ahead_count as i64
    };
    Ok(GitActionStatus {
        branch: parsed.branch,
        upstream_ref: parsed.upstream_ref,
        ahead_count,
        behind_count: parsed.behind_count as i64,
        has_working_tree_changes: parsed.has_working_tree_changes,
    })
}

fn resolve_push_remote_name(cwd: &str, branch: &str) -> Option<String> {
    if let Some(remote) = read_config_nullable(cwd, &format!("branch.{branch}.pushRemote")) {
        if !remote.trim().is_empty() {
            return Some(remote);
        }
    }
    if let Some(remote) = read_config_nullable(cwd, "remote.pushDefault") {
        if !remote.trim().is_empty() {
            return Some(remote);
        }
    }
    primary_remote_name(cwd).ok()
}

fn verify_branch(cwd: &str, expected: Option<&str>) -> Result<(), WsErr> {
    let actual = stdout(cwd, &["branch", "--show-current"], "git branch")?;
    if actual.trim() != expected.unwrap_or_default() {
        return Err(err("The current branch changed. Review the changes again."));
    }
    Ok(())
}

fn push_current_branch(cwd: &str, expected_branch: Option<&str>) -> Result<Value, WsErr> {
    let details = read_action_status(cwd)?;
    if expected_branch.is_some() && details.branch.as_deref() != expected_branch {
        return Err(err("The current branch changed. Review the changes again."));
    }
    let branch = details.branch.clone();
    let Some(branch) = branch.filter(|value| !value.trim().is_empty()) else {
        return Err(err("Cannot push from detached HEAD."));
    };

    let has_no_local_delta = details.ahead_count == 0 && details.behind_count == 0;
    if has_no_local_delta {
        if details.has_upstream() {
            let mut result = serde_json::Map::new();
            result.insert("status".into(), json!("skipped_up_to_date"));
            result.insert("branch".into(), json!(branch));
            if let Some(upstream) = details.upstream_ref.as_deref() {
                result.insert("upstreamBranch".into(), json!(upstream));
            }
            return Ok(Value::Object(result));
        }
        if resolve_base_branch_for_no_upstream(cwd, &branch).is_some() {
            let publish_remote = resolve_push_remote_name(cwd, &branch);
            let Some(publish_remote) = publish_remote else {
                return Ok(json!({"status":"skipped_up_to_date","branch":branch}));
            };
            if remote_branch_exists(cwd, &publish_remote, &branch) {
                return Ok(json!({"status":"skipped_up_to_date","branch":branch}));
            }
        }
    }

    if !details.has_upstream() {
        let Some(publish_remote) = resolve_push_remote_name(cwd, &branch) else {
            return Err(err("Cannot push because no git remote is configured for this repository."));
        };
        verify_branch(cwd, Some(&branch))?;
        git_mutation(
            cwd,
            &["push", "-u", &publish_remote, &branch],
            "git push failed",
        )?;
        return Ok(json!({
            "status":"pushed",
            "branch":branch,
            "upstreamBranch":format!("{publish_remote}/{branch}"),
            "setUpstream":true,
        }));
    }

    if let Some(upstream) = resolve_current_upstream(cwd) {
        let destination = format!("refs/heads/{branch}:refs/heads/{}", upstream.upstream_branch);
        verify_branch(cwd, Some(&branch))?;
        git_mutation(
            cwd,
            &["push", &upstream.remote_name, &destination],
            "git push failed",
        )?;
        return Ok(json!({
            "status":"pushed",
            "branch":branch,
            "upstreamBranch":upstream.upstream_ref,
            "setUpstream":false,
        }));
    }

    verify_branch(cwd, Some(&branch))?;
    git_mutation(cwd, &["push"], "git push failed")?;
    let mut result = serde_json::Map::new();
    result.insert("status".into(), json!("pushed"));
    result.insert("branch".into(), json!(branch));
    if let Some(upstream) = details.upstream_ref.as_deref() {
        result.insert("upstreamBranch".into(), json!(upstream));
    }
    result.insert("setUpstream".into(), json!(false));
    Ok(Value::Object(result))
}

fn resolve_committed_head_restore_ref(
    cwd: &str,
    branch: Option<&str>,
    upstream_ref: Option<&str>,
) -> Result<Option<String>, WsErr> {
    let Some(branch) = branch.filter(|value| !value.trim().is_empty()) else {
        return Ok(None);
    };
    if let Some(upstream_ref) = upstream_ref.filter(|value| !value.trim().is_empty()) {
        return Ok(Some(upstream_ref.to_string()));
    }

    let remote_names = prioritize_remote_names(&list_remote_names(cwd));
    if remote_names.len() > 1 {
        return Err(err(format!(
            "Cannot move committed work to a feature branch because '{branch}' has no upstream and this repository has multiple remotes. Push the branch first or configure its upstream before retrying."
        )));
    }
    for remote_name in remote_names {
        let remote_ref = format!("{remote_name}/{branch}");
        if !git_success(
            cwd,
            &[
                "show-ref",
                "--verify",
                "--quiet",
                &format!("refs/remotes/{remote_ref}"),
            ],
        ) {
            continue;
        }
        git_mutation(
            cwd,
            &[
                "fetch",
                "--quiet",
                "--no-tags",
                &remote_name,
                &format!("+refs/heads/{branch}:refs/remotes/{remote_ref}"),
            ],
            "git fetch failed",
        )?;
        return Ok(Some(remote_ref));
    }
    Err(err(format!(
        "Cannot move committed work to a feature branch because '{branch}' has no upstream or matching remote branch to restore."
    )))
}

// ---------------------------------------------------------------------------------------------
// git.runStackedAction — linear commit/push/create_pr pipeline.
// Progress-event streaming is not emitted natively (recovery/resume bookkeeping
// lives upstream); the returned per-step statuses match the contract.
// ---------------------------------------------------------------------------------------------

fn run_stacked_action(cwd: &str, payload: &Value) -> Result<Value, WsErr> {
    run_stacked_action_streaming(cwd, payload, &mut |_| {})
}

/// The stacked-action pipeline with upstream `GitActionProgressEvent` emission:
/// `action_started` with the phase list, `phase_started` at each step boundary,
/// and the terminal `action_finished`/`action_failed` emitted by the caller so
/// the error path carries the failing phase.
pub(crate) fn run_stacked_action_streaming(
    cwd: &str,
    payload: &Value,
    progress: &mut dyn FnMut(Value),
) -> Result<Value, WsErr> {
    let _mutation_permit = crate::git_domain::acquire_repository_mutation(cwd)?;
    let action_id = payload
        .get("actionId")
        .and_then(Value::as_str)
        .unwrap_or("")
        .to_string();
    let action_kind = payload
        .get("action")
        .and_then(Value::as_str)
        .unwrap_or("")
        .to_string();
    let base = |extra: serde_json::Map<String, Value>| {
        let mut m = serde_json::Map::new();
        m.insert("actionId".into(), json!(action_id));
        m.insert("cwd".into(), json!(cwd));
        m.insert("action".into(), json!(action_kind));
        m.extend(extra);
        Value::Object(m)
    };
    let mut emit = |kind: &str, mut extra: serde_json::Map<String, Value>| {
        extra.insert("kind".into(), json!(kind));
        progress(base(extra));
    };
    #[allow(dead_code)]
    let _phase_started =
        |emit: &mut dyn FnMut(&str, serde_json::Map<String, Value>), phase: &str, label: &str| {
            let mut m = serde_json::Map::new();
            m.insert("phase".into(), json!(phase));
            m.insert("label".into(), json!(label));
            emit("phase_started", m);
        };
    let action = str_arg(payload, "action")?.to_string();
    let wants_commit = matches!(action.as_str(), "commit" | "commit_push" | "commit_push_pr");
    let wants_pr = matches!(action.as_str(), "create_pr" | "commit_push_pr");
    if !(wants_commit || wants_pr || matches!(action.as_str(), "push")) {
        return Err(err(format!("unknown stacked action {action}")));
    }
    require_repo(cwd)?;

    let feature_branch = payload
        .get("featureBranch")
        .and_then(|v| v.as_bool())
        .unwrap_or(false);
    let initial_status = read_action_status(cwd)?;
    if let Some(expected) = payload["expectedBranch"].as_str() {
        if initial_status.branch.as_deref().unwrap_or_default() != expected {
            return Err(err("The current branch changed. Review the changes again."));
        }
    }
    let generation_payload = configured_git_textgen_payload(payload);
    let payload = &generation_payload;
    let wants_push = matches!(action.as_str(), "push" | "commit_push" | "commit_push_pr")
        || (action == "create_pr"
            && (feature_branch || !initial_status.has_upstream() || initial_status.ahead_count > 0));

    {
        let mut phases: Vec<&str> = Vec::new();
        if feature_branch {
            phases.push("branch");
        }
        if wants_commit {
            phases.push("commit");
        }
        if wants_push {
            phases.push("push");
        }
        if wants_pr {
            phases.push("pr");
        }
        let mut m = serde_json::Map::new();
        m.insert("phases".into(), json!(phases));
        emit("action_started", m);
    }

    let allow_dirty = payload
        .get("allowDirtyWorkingTree")
        .and_then(|v| v.as_bool())
        .unwrap_or(false);
    if action == "push" && initial_status.has_working_tree_changes && !allow_dirty {
        return Err(err("Commit or stash local changes before pushing."));
    }
    if action == "create_pr" && initial_status.has_working_tree_changes && !allow_dirty {
        return Err(err("Commit local changes before creating a PR."));
    }
    if !feature_branch && wants_push && initial_status.branch.is_none() {
        return Err(err("Cannot push from detached HEAD."));
    }
    if !feature_branch && wants_pr && initial_status.branch.is_none() {
        return Err(err("Cannot create a pull request from detached HEAD."));
    }
    let committed_head_restore_ref = if feature_branch && !wants_commit {
        resolve_committed_head_restore_ref(
            cwd,
            initial_status.branch.as_deref(),
            initial_status.upstream_ref.as_deref(),
        )?
    } else {
        None
    };

    let file_paths: Vec<String> = payload
        .get("filePaths")
        .and_then(|v| v.as_array())
        .map(|a| {
            a.iter()
                .filter_map(|x| x.as_str().map(String::from))
                .collect()
        })
        .unwrap_or_default();
    if wants_pr && initial_status.behind_count > 0 {
        return Err(err("The current branch is behind upstream. Pull before creating a PR."));
    }
    let initial_head = read_head_ref(cwd);
    let initial_index = if wants_commit { Some(index_tree(cwd, None)?) } else { None };
    let commit_context = if wants_commit {
        prepare_commit_context(cwd, &file_paths)?
    } else {
        None
    };
    let custom_commit_message = payload
        .get("commitMessage")
        .and_then(|v| v.as_str())
        .map(str::trim)
        .filter(|message| !message.is_empty())
        .map(str::to_string)
        .or_else(|| {
            wants_pr.then(|| {
                payload
                    .get("prTitle")
                    .and_then(|v| v.as_str())
                    .map(str::trim)
                    .filter(|message| !message.is_empty())
                    .map(str::to_string)
            })?
        });
    let initial_branch = initial_status.branch.as_deref();
    let suggestion = if let Some((summary, patch, tree)) = commit_context {
        let suggestion = resolve_commit_suggestion(
            cwd,
            initial_branch,
            custom_commit_message.as_deref(),
            payload,
            feature_branch,
            &summary,
            &patch,
        )?;
        verify_branch(cwd, initial_branch)?;
        if Some(index_tree(cwd, None)?) != initial_index {
            return Err(err("The Git index changed. Review the changes again."));
        }
        let check = crate::git_domain::copy_git_index(cwd)?;
        stage_commit_files(cwd, &file_paths, Some(&check.path()))?;
        if index_tree(cwd, Some(&check.path()))? != tree || read_head_ref(cwd) != initial_head {
            return Err(err("The files changed. Review the changes again."));
        }
        Some((suggestion, tree))
    } else {
        None
    };

    // -- branch step -------------------------------------------------------------
    let mut branch_status = "skipped_not_requested";
    let mut branch_name = Value::Null;
    if feature_branch {
        let mut m = serde_json::Map::new();
        m.insert("phase".into(), json!("branch"));
        m.insert("label".into(), json!("Preparing feature branch..."));
        emit("phase_started", m);
        if suggestion.is_none() && wants_commit {
            return Err(err(
                "Cannot create a feature branch because there are no changes to commit.",
            ));
        }
        let preferred = if let Some((suggestion, _)) = &suggestion {
            suggestion
                .branch
                .clone()
                .unwrap_or_else(|| crate::textgen::sanitize_feature_branch_name(&suggestion.subject))
        } else {
            let latest_subject = stdout(cwd, &["log", "-1", "--pretty=%s"], "git log")
                .ok()
                .and_then(|output| {
                    output
                        .lines()
                        .next()
                        .map(str::trim)
                        .filter(|line| !line.is_empty())
                        .map(str::to_string)
                });
            latest_subject.unwrap_or_else(|| {
                initial_branch
                    .map(|branch| format!("{branch}-update"))
                    .unwrap_or_else(|| "feature/update".to_string())
            })
        };
        let name = resolve_auto_feature_branch_name(&local_branch_names(cwd), Some(&preferred));
        verify_branch(cwd, initial_branch)?;
        let out = git_mutation_output(cwd, &["checkout", "-b", &name])
            .map_err(|e| err(format!("failed to spawn git: {}", e.0)))?;
        if !out.succeeded() {
            return Err(err(out.stderr.trim().to_string()));
        }
        if let (Some(original_branch), Some(restore_ref)) = (
            initial_branch,
            committed_head_restore_ref.as_deref(),
        ) {
            git_mutation(
                cwd,
                &["branch", "--force", original_branch, restore_ref],
                "git branch failed",
            )?;
        }
        branch_status = "created";
        branch_name = json!(name);
    }

    // -- commit step -------------------------------------------------------------
    let mut commit_status = if wants_commit {
        "skipped_no_changes"
    } else {
        "skipped_not_requested"
    };
    let mut commit_sha = Value::Null;
    let mut commit_subject = Value::Null;
    let expected_branch = branch_name.as_str().or(initial_branch);
    if let Some((suggestion, tree)) = suggestion {
        {
            let mut m = serde_json::Map::new();
            m.insert("phase".into(), json!("commit"));
            m.insert("label".into(), json!("Committing..."));
            emit("phase_started", m);
        }
        let mut args = vec![
            "commit".to_string(),
            "-m".to_string(),
            suggestion.subject.clone(),
        ];
        if !suggestion.body.trim().is_empty() {
            args.push("-m".to_string());
            args.push(suggestion.body.trim().to_string());
        }
        verify_branch(cwd, expected_branch)?;
        if read_head_ref(cwd) != initial_head || Some(index_tree(cwd, None)?) != initial_index {
            return Err(err("The Git index changed. Review the changes again."));
        }
        stage_commit_files(cwd, &file_paths, None)?;
        if file_paths.is_empty() {
            if index_tree(cwd, None)? != tree {
                return Err(err("The files changed. Review the changes again."));
            }
        } else {
            args.insert(0, "--literal-pathspecs".into());
            args.extend(["--only".into(), "--".into()]);
            args.extend(file_paths);
        }
        verify_branch(cwd, expected_branch)?;
        run_git_commit_with_progress(cwd, &args, &mut |kind, extra| {
            emit(kind, extra);
        })?;
        commit_status = "created";
        commit_sha = json!(
            stdout(cwd, &["rev-parse", "HEAD"], "rev-parse")?
                .trim()
                .to_string()
        );
        commit_subject = json!(suggestion.subject);
    }

    // -- push step ---------------------------------------------------------------
    if wants_push {
        let mut m = serde_json::Map::new();
        m.insert("phase".into(), json!("push"));
        m.insert("label".into(), json!("Pushing..."));
        emit("phase_started", m);
    }
    let mut push_status = "skipped_not_requested";
    let mut push_branch = Value::Null;
    let mut push_upstream = Value::Null;
    let mut set_upstream = false;
    if wants_push {
        let pushed = push_current_branch(cwd, expected_branch)?;
        push_status = match pushed.get("status").and_then(Value::as_str) {
            Some("skipped_up_to_date") => "skipped_up_to_date",
            _ => "pushed",
        };
        push_branch = pushed.get("branch").cloned().unwrap_or(Value::Null);
        push_upstream = pushed
            .get("upstreamBranch")
            .cloned()
            .unwrap_or(Value::Null);
        set_upstream = pushed
            .get("setUpstream")
            .and_then(Value::as_bool)
            .unwrap_or(false);
    }

    // -- pr step -----------------------------------------------------------------
    if wants_pr {
        let mut m = serde_json::Map::new();
        m.insert("phase".into(), json!("pr"));
        m.insert("label".into(), json!("Creating PR..."));
        emit("phase_started", m);
    }
    let mut pr_status = "skipped_not_requested";
    let mut pr_url = Value::Null;
    let mut pr_number = Value::Null;
    let mut pr_base = Value::Null;
    let mut pr_head = Value::Null;
    let mut pr_title = Value::Null;
    if wants_pr {
        verify_branch(cwd, expected_branch)?;
        let local_head = expected_branch.ok_or_else(|| err("not on a branch"))?.to_owned();
        let upstream_ref = crate::git_domain::upstream_branch(cwd);
        if upstream_ref.is_none() {
            return Err(err(
                "Current branch has not been pushed. Push before creating a PR.",
            ));
        }
        let head_context =
            resolve_branch_head_context(cwd, &local_head, upstream_ref.as_deref());
        if let Some(pr) = find_open_pr(cwd, &head_context)? {
            pr_status = "opened_existing";
            pr_url = json!(pr.url);
            pr_number = json!(pr.number);
            pr_title = json!(pr.title);
            pr_base = json!(pr.base_ref_name);
            pr_head = json!(pr.head_ref_name);
        } else {
            let base = resolve_pr_base_branch(
                cwd,
                &local_head,
                upstream_ref.as_deref(),
                head_context.is_cross_repository,
            );
            if !head_context.is_cross_repository && base == head_context.head_branch {
                return Err(err(format!(
                    "Cannot create a pull request from '{}' into itself. Create or switch to a feature branch and retry.",
                    head_context.head_branch
                )));
            }
            pr_base = json!(base.clone());
            pr_head = json!(head_context.head_branch.clone());
            let explicit_title = payload
                .get("prTitle")
                .and_then(|v| v.as_str())
                .map(str::to_string);
            let explicit_body = payload
                .get("prBody")
                .and_then(|v| v.as_str())
                .map(str::to_string);
            let template_remote_name = if head_context.is_cross_repository {
                read_config_nullable(cwd, "remote.origin.url").map(|_| "origin".to_string())
            } else {
                head_context.remote_name.clone()
            };
            let pr_head_commit = read_head_ref(cwd);
            let generated = if explicit_title.is_none() || explicit_body.is_none() {
                Some(generate_pr_content(
                    cwd,
                    &base,
                    &head_context.head_branch,
                    template_remote_name.as_deref(),
                    payload,
                )?)
            } else {
                None
            };
            let title = explicit_title
                .or_else(|| generated.as_ref().map(|(title, _)| title.clone()))
                .ok_or_else(|| err("could not determine a PR title"))?;
            let body = explicit_body
                .or_else(|| generated.map(|(_, body)| body))
                .unwrap_or_default();
            verify_branch(cwd, expected_branch)?;
            if read_head_ref(cwd) != pr_head_commit || crate::git_domain::upstream_branch(cwd) != upstream_ref {
                return Err(err("The PR branch changed. Review the changes again."));
            }
            let body_file = std::env::temp_dir().join(format!(
                "synara-pr-body-{}-{}.md",
                std::process::id(),
                uuid_short()
            ));
            let final_body = if git_attribution_enabled() {
                append_pull_request_attribution(&body)
            } else {
                body
            };
            std::fs::write(&body_file, final_body).map_err(|error| {
                err(format!(
                    "Failed to write pull request body temp file: {error}"
                ))
            })?;
            let mut args = vec![
                "pr".to_string(),
                "create".to_string(),
                "--base".to_string(),
                base.clone(),
                "--head".to_string(),
                head_context.preferred_head_selector.clone(),
                "--title".to_string(),
                title.clone(),
                "--body-file".to_string(),
                body_file.display().to_string(),
            ];
            if payload
                .get("prDraft")
                .and_then(|v| v.as_bool())
                .unwrap_or(false)
            {
                args.push("--draft".to_string());
            }
            let create_result = crate::github_inbox::gh_run_allow_nonzero(&args, cwd);
            invalidate_status_pull_request_lookups();
            let _ = std::fs::remove_file(&body_file);
            let out = create_result.map_err(gh_err)?;
            if out.code != 0 {
                let message = combine_process_messages(&out.stdout, &out.stderr);
                if is_pull_request_already_exists_error(&message) {
                    if let Some(existing) =
                        resolve_already_existing_pull_request(cwd, &message, &head_context)?
                    {
                        pr_status = "opened_existing";
                        pr_url = json!(existing.url);
                        pr_number = json!(existing.number);
                        pr_title = json!(existing.title);
                        pr_base = json!(existing.base_ref_name);
                        pr_head = json!(existing.head_ref_name);
                    } else {
                        return Err(err(if message.is_empty() {
                            format!("gh pr create failed with exit code {}", out.code)
                        } else {
                            summarize_error(&message)
                        }));
                    }
                } else {
                    return Err(err(if message.is_empty() {
                        format!("gh pr create failed with exit code {}", out.code)
                    } else {
                        summarize_error(&message)
                    }));
                }
            } else if let Some(created) = find_open_pr(cwd, &head_context)? {
                pr_status = "created";
                pr_url = json!(created.url);
                pr_number = json!(created.number);
                pr_title = json!(created.title);
                pr_base = json!(created.base_ref_name);
                pr_head = json!(created.head_ref_name);
            } else {
                pr_status = "created";
                pr_title = json!(title);
            }
        }
    }

    let result = json!({
        "action": action,
        "branch": {"status": branch_status, "name": branch_name},
        "commit": {"status": commit_status, "commitSha": commit_sha, "subject": commit_subject},
        "push": {
            "status": push_status,
            "branch": push_branch,
            "upstreamBranch": push_upstream,
            "setUpstream": set_upstream,
        },
        "pr": {
            "status": pr_status,
            "url": pr_url,
            "number": pr_number,
            "baseBranch": pr_base,
            "headBranch": pr_head,
            "title": pr_title,
        },
    });
    let mut m = serde_json::Map::new();
    m.insert("result".into(), result.clone());
    emit("action_finished", m);
    Ok(result)
}

// ---------------------------------------------------------------------------------------------
// git.handoffThread — transactional thread re-homing between Local and a worktree,
// ported from upstream GitManager.handoffThread. The WS entry point lives in
// git_handoff.rs, which wraps this filesystem state machine in the durable
// operation journal and startup recovery.
// ---------------------------------------------------------------------------------------------

fn handoff_opt_str(payload: &Value, key: &str) -> Option<String> {
    payload
        .get(key)
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(String::from)
}

fn read_head_ref(cwd: &str) -> Option<String> {
    let output = git_read_output_with_timeout(
        cwd,
        &["rev-parse", "HEAD"],
        std::time::Duration::from_secs(5),
    )
    .ok()?;
    if !output.succeeded() {
        return None;
    }
    let trimmed = output.stdout.trim().to_string();
    (!trimmed.is_empty()).then_some(trimmed)
}

fn read_stash_ref(cwd: &str) -> Option<String> {
    let output = git_read_output_with_timeout(
        cwd,
        &["rev-parse", "--verify", "--quiet", "refs/stash"],
        std::time::Duration::from_secs(5),
    )
    .ok()?;
    if !output.succeeded() {
        return None;
    }
    let trimmed = output.stdout.trim().to_string();
    (!trimmed.is_empty()).then_some(trimmed)
}

fn has_worktree_changes(cwd: &str) -> bool {
    git_default_read_output(cwd, &["status", "--porcelain"])
        .ok()
        .map(|output| !output.stdout.trim().is_empty())
        .unwrap_or(false)
}

struct StashEntry {
    had_changes: bool,
    stash_ref: Option<String>,
}

fn stash_working_tree(cwd: &str, label: &str) -> Result<StashEntry, WsErr> {
    if !has_worktree_changes(cwd) {
        return Ok(StashEntry {
            had_changes: false,
            stash_ref: None,
        });
    }
    let before = read_stash_ref(cwd);
    let out = git_mutation_output(cwd, &["stash", "push", "--include-untracked", "-m", label])
        .map_err(|e| err(format!("failed to spawn git: {}", e.0)))?;
    if !out.succeeded() {
        return Err(err(format!(
            "git stash push failed: {}",
            out.stderr.trim().lines().next().unwrap_or("git failed")
        )));
    }
    let after = read_stash_ref(cwd);
    if after == before {
        return Err(err(
            "Git did not create a stash entry while preparing the thread handoff.",
        ));
    }
    Ok(StashEntry {
        had_changes: true,
        stash_ref: after,
    })
}

struct PopResult {
    conflicts: bool,
    message: Option<String>,
}

fn drop_stash_by_sha(cwd: &str, sha: &str) {
    let Ok(out) = git_read_output_with_timeout(
        cwd,
        &["stash", "list", "--format=%H"],
        std::time::Duration::from_secs(5),
    ) else {
        return;
    };
    if !out.succeeded() {
        return;
    }
    let index = out
        .stdout
        .lines()
        .map(str::trim)
        .filter(|l| !l.is_empty())
        .position(|l| l == sha);
    if let Some(i) = index {
        let _ = git_mutation_output(cwd, &["stash", "drop", &format!("stash@{{{i}}}")]);
    }
}

fn pop_stash(cwd: &str, stash_ref: Option<&str>) -> PopResult {
    let Some(sha) = stash_ref else {
        return PopResult {
            conflicts: false,
            message: None,
        };
    };
    // Apply by SHA (accepted for any stash-shaped commit) then drop the matching
    // list entry on success, upstream pop-style semantics.
    let result = git_mutation_output(cwd, &["stash", "apply", "--index", sha])
        .map_err(|e| err(format!("failed to spawn git: {}", e.0)));
    match result {
        Ok(out) if out.succeeded() => {
            drop_stash_by_sha(cwd, sha);
            PopResult {
                conflicts: false,
                message: None,
            }
        }
        Ok(out) => {
            let combined = format!("{}{}", out.stdout, out.stderr);
            PopResult {
                conflicts: true,
                message: Some(
                    combined
                        .trim()
                        .lines()
                        .next()
                        .unwrap_or("Git reported conflicts while applying the handed off changes.")
                        .to_string(),
                ),
            }
        }
        Err(e) => PopResult {
            conflicts: true,
            message: Some(format!(
                "Git reported conflicts while applying the handed off changes. ({})",
                e.0
            )),
        },
    }
}

fn checkout_detached(cwd: &str, refspec: &str) -> Result<(), WsErr> {
    let out = git_mutation_output(cwd, &["checkout", "--detach", refspec])
        .map_err(|e| err(format!("failed to spawn git: {}", e.0)))?;
    if !out.succeeded() {
        return Err(err(format!(
            "git checkout failed: {}",
            out.stderr.trim().lines().next().unwrap_or("git failed")
        )));
    }
    Ok(())
}

const CHECKOUT_REF_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(5);
const CHECKOUT_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(10);

fn parse_tracking_branch_by_upstream_ref(stdout: &str, upstream_ref: &str) -> Option<String> {
    for line in stdout.lines() {
        let trimmed_line = line.trim();
        if trimmed_line.is_empty() {
            continue;
        }
        let (branch_name_raw, upstream_branch_raw) =
            trimmed_line.split_once('\t').unwrap_or((trimmed_line, ""));
        let branch_name = branch_name_raw.trim();
        let upstream_branch = upstream_branch_raw.trim();
        if branch_name.is_empty() || upstream_branch.is_empty() {
            continue;
        }
        if upstream_branch == upstream_ref {
            return Some(branch_name.to_string());
        }
    }
    None
}

fn derive_local_branch_name_from_remote_ref(branch_name: &str) -> Option<String> {
    let separator_index = branch_name.find('/')?;
    if separator_index == 0 || separator_index == branch_name.len() - 1 {
        return None;
    }
    let local_branch = branch_name[separator_index + 1..].trim();
    (!local_branch.is_empty()).then(|| local_branch.to_string())
}

fn capture_dirty_worktree_files(stderr: &str, head: &str, tail: &str) -> Option<Vec<String>> {
    let start = stderr.find(head)?;
    let after_head = &stderr[start + head.len()..];
    let after_operation = after_head
        .strip_prefix("checkout:")
        .or_else(|| after_head.strip_prefix("merge:"))?;
    let after_whitespace = after_operation.trim_start();
    let end = after_whitespace.find(tail)?;
    let files: Vec<String> = after_whitespace[..end]
        .lines()
        .map(str::trim)
        .filter(|line| !line.is_empty())
        .map(str::to_string)
        .collect();
    (!files.is_empty()).then_some(files)
}

fn parse_dirty_worktree_files(stderr: &str) -> Option<Vec<String>> {
    capture_dirty_worktree_files(
        stderr,
        "Your local changes to the following files would be overwritten by ",
        "Please commit your changes or stash them",
    )
    .or_else(|| {
        capture_dirty_worktree_files(
            stderr,
            "The following untracked working tree files would be overwritten by ",
            "Please move or remove them",
        )
    })
}

/// Upstream `GitCore.resolveCheckoutBranchArgs`: resolve local/tracking/remote
/// checkout arguments before invoking git.
pub(crate) fn resolve_checkout_branch_args(
    cwd: &str,
    branch: &str,
) -> Result<Vec<String>, WsErr> {
    let local_ref = format!("refs/heads/{branch}");
    let local_args = ["show-ref", "--verify", "--quiet", local_ref.as_str()];
    let local_output = git_timed_output(
        "GitCore.checkoutBranch.localInputExists",
        cwd,
        &local_args,
        CHECKOUT_REF_TIMEOUT,
    )?;
    let local_input_exists = local_output.code == 0;

    let remote_ref = format!("refs/remotes/{branch}");
    let remote_args = ["show-ref", "--verify", "--quiet", remote_ref.as_str()];
    let remote_output = git_timed_output(
        "GitCore.checkoutBranch.remoteExists",
        cwd,
        &remote_args,
        CHECKOUT_REF_TIMEOUT,
    )?;
    let remote_exists = remote_output.code == 0;

    let local_tracking_branch = if remote_exists {
        let tracking_args = [
            "for-each-ref",
            "--format=%(refname:short)\t%(upstream:short)",
            "refs/heads",
        ];
        let tracking_output = git_timed_output(
            "GitCore.checkoutBranch.localTrackingBranch",
            cwd,
            &tracking_args,
            CHECKOUT_REF_TIMEOUT,
        )?;
        if tracking_output.code == 0 {
            parse_tracking_branch_by_upstream_ref(&tracking_output.stdout, branch)
        } else {
            None
        }
    } else {
        None
    };

    let local_tracked_branch_candidate = derive_local_branch_name_from_remote_ref(branch);
    let local_tracked_branch_target_exists = if remote_exists {
        match local_tracked_branch_candidate.as_deref() {
            Some(candidate) => {
                let target_ref = format!("refs/heads/{candidate}");
                let target_args = ["show-ref", "--verify", "--quiet", target_ref.as_str()];
                let target_output = git_timed_output(
                    "GitCore.checkoutBranch.localTrackedBranchTargetExists",
                    cwd,
                    &target_args,
                    CHECKOUT_REF_TIMEOUT,
                )?;
                target_output.code == 0
            }
            None => false,
        }
    } else {
        false
    };

    let checkout_args = if local_input_exists {
        vec!["checkout".to_string(), branch.to_string()]
    } else if remote_exists && local_tracking_branch.is_none() && local_tracked_branch_target_exists {
        vec!["checkout".to_string(), branch.to_string()]
    } else if remote_exists && local_tracking_branch.is_none() {
        vec![
            "checkout".to_string(),
            "--track".to_string(),
            branch.to_string(),
        ]
    } else if let Some(local_tracking_branch) = local_tracking_branch {
        vec!["checkout".to_string(), local_tracking_branch]
    } else {
        vec!["checkout".to_string(), branch.to_string()]
    };

    Ok(checkout_args)
}

/// Upstream `GitCore.checkoutBranch`: resolve arguments, run the checkout with
/// a finite timeout, and translate dirty-worktree failures.
pub(crate) fn checkout_branch(cwd: &str, branch: &str) -> Result<(), WsErr> {
    let checkout_args = resolve_checkout_branch_args(cwd, branch)?;
    let arg_refs: Vec<&str> = checkout_args.iter().map(String::as_str).collect();
    let operation = "GitCore.checkoutBranch.checkout";
    let output = git_timed_output(operation, cwd, &arg_refs, CHECKOUT_TIMEOUT)?;
    if output.code != 0 {
        if let Some(conflicting_files) = parse_dirty_worktree_files(&output.stderr) {
            let file_list = conflicting_files
                .iter()
                .map(|file| format!("  - {file}"))
                .collect::<Vec<_>>()
                .join("\n");
            return Err(err(format!(
                "Uncommitted changes block checkout to {branch}:\n{file_list}"
            )));
        }
        let stderr = output.stderr.trim();
        let detail = if stderr.is_empty() {
            "git checkout failed"
        } else {
            stderr
        };
        return Err(git_command_error(operation, cwd, &arg_refs, detail));
    }
    Ok(())
}

fn list_local_branches(cwd: &str) -> Vec<String> {
    let Ok(output) = git_read_output_with_timeout(
        cwd,
        &["branch", "--format=%(refname:short)"],
        std::time::Duration::from_secs(10),
    ) else {
        return Vec::new();
    };
    if !output.succeeded() {
        return Vec::new();
    }
    output
        .stdout
        .lines()
        .map(str::trim)
        .filter(|l| !l.is_empty())
        .map(String::from)
        .collect()
}

struct Recovery {
    checkout_restored: bool,
    stash_restored: bool,
    worktree_recreated: bool,
    worktree_removed: bool,
    worktree_changes_restored: bool,
    local_changes_restored: bool,
    notes: Vec<String>,
}

impl Recovery {
    fn new() -> Self {
        Self {
            checkout_restored: false,
            stash_restored: false,
            worktree_recreated: false,
            worktree_removed: false,
            worktree_changes_restored: false,
            local_changes_restored: false,
            notes: Vec::new(),
        }
    }
}

/// Restore the local checkout to its original branch (or detached HEAD) and
/// reapply the preserved stash, upstream restoreLocalHandoffSource.
fn restore_local_source(
    cwd: &str,
    original_branch: Option<&str>,
    original_head: Option<&str>,
    stash_ref: Option<&str>,
) -> Recovery {
    let mut rec = Recovery::new();
    if let Some(branch) = original_branch {
        rec.checkout_restored = checkout_branch(cwd, branch).is_ok();
    } else if let Some(head) = original_head {
        rec.checkout_restored = checkout_detached(cwd, head).is_ok();
    }
    if !rec.checkout_restored {
        rec.notes
            .push("Restore the checkout manually before retrying.".to_string());
    }
    if stash_ref.is_some() {
        rec.stash_restored = !pop_stash(cwd, stash_ref).conflicts;
        rec.local_changes_restored = rec.stash_restored;
    }
    rec
}

/// Recreate a removed worktree at its branch or ref and reapply its stashed
/// changes, shared by the local-handoff recovery paths.
fn recreate_worktree(
    cwd: &str,
    worktree_path: Option<&str>,
    branch: Option<&str>,
    refspec: Option<&str>,
    worktree_stash: Option<&str>,
) -> (bool, bool) {
    let Some(path) = worktree_path else {
        return (false, false);
    };
    let target = branch
        .map(String::from)
        .or_else(|| refspec.map(String::from));
    let Some(target) = target else {
        return (false, false);
    };
    let recreated = if branch.is_some() {
        git_mutation_output(cwd, &["worktree", "add", path, &target])
            .map(|o| o.succeeded())
            .unwrap_or(false)
    } else {
        git_mutation_output(cwd, &["worktree", "add", "--detach", path, &target])
            .map(|o| o.succeeded())
            .unwrap_or(false)
    };
    if !recreated {
        return (false, false);
    }
    let changes = if worktree_stash.is_some() {
        !pop_stash(path, worktree_stash).conflicts
    } else {
        false
    };
    (true, changes)
}

pub(crate) fn handoff_thread(cwd: &str, payload: &Value) -> Result<Value, WsErr> {
    let _mutation_permit = crate::git_domain::acquire_repository_mutation(cwd)?;
    require_repo(cwd)?;
    let target_mode = str_arg(payload, "targetMode")?;
    let current_branch = handoff_opt_str(payload, "currentBranch");
    let worktree_path = handoff_opt_str(payload, "worktreePath");
    let assoc_path = handoff_opt_str(payload, "associatedWorktreePath");
    let assoc_branch = handoff_opt_str(payload, "associatedWorktreeBranch");
    let assoc_ref = handoff_opt_str(payload, "associatedWorktreeRef");
    let preferred_local = handoff_opt_str(payload, "preferredLocalBranch");
    let preferred_base = handoff_opt_str(payload, "preferredWorktreeBaseBranch");
    let preferred_new_name = handoff_opt_str(payload, "preferredNewWorktreeName");

    let local_branch_now = stdout(cwd, &["branch", "--show-current"], "git")
        .map(|s| s.trim().to_string())
        .ok()
        .filter(|s| !s.is_empty());

    if target_mode == "local" {
        let Some(wt_path) = worktree_path.clone() else {
            return Err(err(
                "Cannot hand off to Local because this thread does not have a materialized worktree.",
            ));
        };
        let wt_head = read_head_ref(&wt_path);
        let target_local_branch = current_branch
            .clone()
            .or_else(|| assoc_branch.clone())
            .or_else(|| preferred_local.clone());
        if target_local_branch.is_none() && wt_head.is_none() {
            return Err(err(
                "Cannot hand off to Local because the worktree thread does not have a recoverable HEAD reference.",
            ));
        }
        let associated_path = assoc_path.clone().or_else(|| Some(wt_path.clone()));
        let associated_branch = assoc_branch.clone().or_else(|| current_branch.clone());
        let associated_ref = assoc_ref
            .clone()
            .or_else(|| wt_head.clone())
            .or_else(|| associated_branch.clone());
        let original_local_branch = local_branch_now.clone();
        let original_local_head = read_head_ref(cwd);

        let preserved_local = stash_working_tree(
            cwd,
            &format!("synara preserve local handoff {}", uuid_short()),
        )?;
        let source_stash = stash_working_tree(
            &wt_path,
            &format!("synara handoff to local {}", uuid_short()),
        )?;

        // Remove the worktree; on failure restore both stashes before failing.
        let removed = detach_worktree_links(&wt_path).is_ok()
            && git_mutation_output(cwd, &["worktree", "remove", "--force", &wt_path])
                .map(|o| o.succeeded())
                .unwrap_or(false);
        if !removed {
            let _ = pop_stash(&wt_path, source_stash.stash_ref.as_deref());
            let _ = pop_stash(cwd, preserved_local.stash_ref.as_deref());
            return Err(err(
                "git worktree remove failed during the handoff; stashes were restored.",
            ));
        }

        // Move the local checkout onto the target branch (or detach at the worktree HEAD).
        let mut checkout_failed: Option<WsErr> = None;
        if let Some(tb) = &target_local_branch {
            if local_branch_now.as_deref() != Some(tb.as_str()) {
                if let Err(e) = checkout_branch(cwd, tb) {
                    checkout_failed = Some(e);
                }
            }
        } else if let Some(head) = &wt_head {
            if let Err(e) = checkout_detached(cwd, head) {
                checkout_failed = Some(e);
            }
        }
        if let Some(e) = checkout_failed {
            // Restore the removed worktree and both stashes, then fail.
            let (recreated, wt_changes) = recreate_worktree(
                cwd,
                associated_path.as_deref(),
                associated_branch.as_deref(),
                associated_ref.as_deref(),
                source_stash.stash_ref.as_deref(),
            );
            let local_restored = !pop_stash(cwd, preserved_local.stash_ref.as_deref()).conflicts;
            let detail = format!(
                "{} {} {} {}",
                e.0,
                if recreated {
                    "The original worktree was recreated."
                } else {
                    "The original worktree could not be recreated automatically."
                },
                if wt_changes {
                    "Recovered worktree changes were reapplied."
                } else {
                    "Recovered worktree changes remain in the Git stash."
                },
                if local_restored {
                    "Previous local changes were restored."
                } else {
                    "Previous local changes remain in the Git stash."
                },
            );
            return Err(err(detail));
        }

        // Apply the thread's changes onto Local.
        let transfer = pop_stash(cwd, source_stash.stash_ref.as_deref());
        if transfer.conflicts {
            // Roll back: restore original checkout, recreate the worktree with its changes.
            let rec = restore_local_source(
                cwd,
                original_local_branch.as_deref(),
                original_local_head.as_deref(),
                preserved_local.stash_ref.as_deref(),
            );
            let (recreated, wt_changes) = recreate_worktree(
                cwd,
                associated_path.as_deref(),
                associated_branch.as_deref(),
                associated_ref.as_deref(),
                source_stash.stash_ref.as_deref(),
            );
            let detail = format!(
                "{} The handoff was rolled back so the thread stays in its worktree. {} {} {} {}",
                transfer
                    .message
                    .as_deref()
                    .unwrap_or("Git reported conflicts while applying the handed off changes."),
                if recreated {
                    "The original worktree was recreated."
                } else {
                    "The original worktree could not be recreated automatically."
                },
                if wt_changes {
                    "The thread changes were restored to that worktree."
                } else {
                    "The thread changes remain in the Git stash."
                },
                if rec.checkout_restored {
                    "Local checkout was restored."
                } else {
                    "Local checkout could not be fully restored automatically."
                },
                if rec.local_changes_restored {
                    "Previous local changes were restored."
                } else {
                    "Previous local changes remain in the Git stash."
                },
            );
            return Err(err(detail));
        }

        let local_transfer = pop_stash(cwd, preserved_local.stash_ref.as_deref());
        let moved = source_stash.had_changes;
        let restored = preserved_local.had_changes;
        let label = target_local_branch
            .as_ref()
            .map(|b| format!("main local checkout on '{b}'"))
            .unwrap_or_else(|| "local checkout in detached HEAD".to_string());
        let base = match (moved, restored) {
            (true, true) => format!(
                "Moved the thread back to the {label}, carried its uncommitted work over, and restored your previous local changes."
            ),
            (true, false) => format!(
                "Moved the thread back to the {label} and carried its uncommitted work over."
            ),
            (false, true) => format!(
                "Moved the thread back to the {label} and restored your previous local changes."
            ),
            (false, false) => format!("Moved the thread back to the {label}."),
        };
        let message = if local_transfer.conflicts {
            format!(
                "{}\nYour previous local stash entry was kept for recovery.",
                local_transfer.message.as_deref().unwrap_or(
                    "Git reported conflicts while restoring your previous local changes."
                )
            )
        } else {
            base
        };
        return Ok(json!({
            "targetMode": "local",
            "branch": target_local_branch,
            "worktreePath": null,
            "associatedWorktreePath": associated_path,
            "associatedWorktreeBranch": associated_branch,
            "associatedWorktreeRef": associated_ref,
            "changesTransferred": moved || restored,
            "conflictsDetected": local_transfer.conflicts,
            "message": message,
        }));
    }

    // target_mode == "worktree"
    let intent_name = preferred_new_name.clone();
    let reuse = assoc_path.is_some() || assoc_branch.is_some() || assoc_ref.is_some();
    if intent_name.is_none() && !reuse {
        return Err(err(
            "Cannot hand off to a worktree because no worktree target is available.",
        ));
    }
    let base_branch = preferred_base
        .clone()
        .or_else(|| current_branch.clone())
        .or_else(|| local_branch_now.clone());
    if base_branch.is_none() && assoc_branch.is_none() && assoc_ref.is_none() {
        return Err(err(
            "Select a base branch before handing off this thread to a worktree.",
        ));
    }

    let source_stash =
        stash_working_tree(cwd, &format!("synara handoff to worktree {}", uuid_short()))?;
    let source_branch = local_branch_now.clone().or_else(|| current_branch.clone());
    let source_head = read_head_ref(cwd);
    let mut foreground_after = local_branch_now.clone();

    // If Local is on the branch the worktree will take, move Local aside first.
    if source_branch.is_some() && source_branch == assoc_branch {
        let excluded = assoc_branch.clone().unwrap_or_default();
        let fallback = list_local_branches(cwd)
            .into_iter()
            .find(|b| *b != excluded);
        match fallback {
            None => {
                let Some(head) = source_head.clone() else {
                    let _ = pop_stash(cwd, source_stash.stash_ref.as_deref());
                    return Err(err(format!(
                        "Cannot hand off '{excluded}' to a worktree because there is no recoverable local HEAD reference available."
                    )));
                };
                if let Err(e) = checkout_detached(cwd, &head) {
                    let _ = pop_stash(cwd, source_stash.stash_ref.as_deref());
                    return Err(e);
                }
                foreground_after = None;
            }
            Some(fb) => {
                if let Err(e) = checkout_branch(cwd, &fb) {
                    let _ = pop_stash(cwd, source_stash.stash_ref.as_deref());
                    return Err(e);
                }
                foreground_after = Some(fb);
            }
        }
    }

    // Materialize the worktree.
    let created: Result<(String, Option<String>), WsErr> = (|| {
        if let (Some(aref), None) = (assoc_ref.clone(), assoc_branch.clone()) {
            let v = create_detached_worktree(cwd, &json!({"ref": aref, "path": assoc_path}))?;
            let path = v
                .pointer("/worktree/path")
                .and_then(Value::as_str)
                .unwrap_or_default()
                .to_string();
            return Ok((path, None));
        }
        if let Some(name) = &intent_name {
            if list_local_branches(cwd).iter().any(|b| b == name) {
                let v = crate::git_domain::handle(
                    "git.createWorktree",
                    &json!({"cwd": cwd, "branch": name, "path": assoc_path}),
                )?;
                let path = v
                    .as_ref()
                    .and_then(|v| v.pointer("/worktree/path"))
                    .and_then(Value::as_str)
                    .unwrap_or_default()
                    .to_string();
                return Ok((path, Some(name.clone())));
            }
            let Some(base) = &base_branch else {
                return Err(err("Select a base branch before creating a new worktree."));
            };
            let v = crate::git_domain::handle(
                "git.createWorktree",
                &json!({"cwd": cwd, "branch": base, "newBranch": name}),
            )?;
            let path = v
                .as_ref()
                .and_then(|v| v.pointer("/worktree/path"))
                .and_then(Value::as_str)
                .unwrap_or_default()
                .to_string();
            if path.is_empty() {
                return Err(err("createWorktree did not return a path"));
            }
            return Ok((path, Some(name.clone())));
        }
        if let Some(ab) = &assoc_branch {
            if list_local_branches(cwd).iter().any(|b| b == ab) {
                let v = crate::git_domain::handle(
                    "git.createWorktree",
                    &json!({"cwd": cwd, "branch": ab, "path": assoc_path}),
                )?;
                let path = v
                    .as_ref()
                    .and_then(|v| v.pointer("/worktree/path"))
                    .and_then(Value::as_str)
                    .unwrap_or_default()
                    .to_string();
                return Ok((path, Some(ab.clone())));
            }
            if base_branch.is_none() {
                let v = create_detached_worktree(cwd, &json!({"ref": ab, "path": assoc_path}))?;
                let path = v
                    .pointer("/worktree/path")
                    .and_then(Value::as_str)
                    .unwrap_or_default()
                    .to_string();
                return Ok((path, None));
            }
            let v = crate::git_domain::handle(
                "git.createWorktree",
                &json!({"cwd": cwd, "branch": base_branch, "newBranch": ab, "path": assoc_path}),
            )?;
            let path = v
                .as_ref()
                .and_then(|v| v.pointer("/worktree/path"))
                .and_then(Value::as_str)
                .unwrap_or_default()
                .to_string();
            return Ok((path, Some(ab.clone())));
        }
        let target = base_branch
            .clone()
            .or_else(|| assoc_ref.clone())
            .ok_or_else(|| err("no worktree target"))?;
        let v = create_detached_worktree(cwd, &json!({"ref": target, "path": assoc_path}))?;
        let path = v
            .pointer("/worktree/path")
            .and_then(Value::as_str)
            .unwrap_or_default()
            .to_string();
        Ok((path, None))
    })();

    let (wt_created_path, wt_created_branch) = match created {
        Ok(v) => v,
        Err(e) => {
            let rec = restore_local_source(
                cwd,
                source_branch.as_deref(),
                source_head.as_deref(),
                source_stash.stash_ref.as_deref(),
            );
            let detail = format!(
                "{} {} {}",
                e.0,
                if rec.checkout_restored {
                    "Local checkout was restored."
                } else {
                    "Local checkout could not be fully restored automatically."
                },
                if rec.stash_restored {
                    "Previous local changes were restored."
                } else {
                    "Previous local changes remain in the Git stash."
                },
            );
            return Err(err(detail));
        }
    };

    // Transfer the stashed changes into the worktree.
    let transfer = pop_stash(&wt_created_path, source_stash.stash_ref.as_deref());
    if transfer.conflicts {
        let removed = detach_worktree_links(&wt_created_path).is_ok()
            && git_mutation_output(cwd, &["worktree", "remove", "--force", &wt_created_path])
                .map(|o| o.succeeded())
                .unwrap_or(false);
        // The pop partially applied in the worktree; the stash entry itself
        // survives because apply-by-sha only drops on success.
        let rec = restore_local_source(
            cwd,
            source_branch.as_deref(),
            source_head.as_deref(),
            source_stash.stash_ref.as_deref(),
        );
        let detail = format!(
            "{} The stash entry was kept for recovery. {} {} {}",
            transfer
                .message
                .as_deref()
                .unwrap_or("Git reported conflicts while applying the handed off changes."),
            if removed {
                "The new worktree was removed."
            } else {
                "The new worktree could not be removed automatically."
            },
            if rec.checkout_restored {
                "Local checkout was restored."
            } else {
                "Local checkout could not be fully restored automatically."
            },
            if rec.stash_restored {
                "Previous local changes were restored."
            } else {
                "Previous local changes remain in the Git stash. Run `git stash list` in Local to recover them."
            },
        );
        return Err(err(detail));
    }

    let materialized_branch = stdout(&wt_created_path, &["branch", "--show-current"], "git")
        .map(|s| s.trim().to_string())
        .ok()
        .filter(|s| !s.is_empty())
        .or(wt_created_branch);
    let materialized_ref = read_head_ref(&wt_created_path).or_else(|| materialized_branch.clone());
    if let Some(branch) = &materialized_branch {
        // Publishing is best-effort: local-only repositories still hand off fine.
        let _ = git_mutation_output(&wt_created_path, &["push", "-u", "origin", branch]);
    }

    let moved = source_stash.had_changes;
    let summary = if foreground_after.is_some() && foreground_after != source_branch {
        format!(
            "The thread moved into its worktree and Local returned to '{}'.",
            foreground_after.as_deref().unwrap_or_default()
        )
    } else if foreground_after.is_none() && source_branch == assoc_branch {
        "The thread moved into its worktree and Local returned to a detached HEAD.".to_string()
    } else {
        "The thread moved into its worktree.".to_string()
    };
    let message = if moved {
        format!("{summary} Uncommitted local changes were carried over.")
    } else {
        summary
    };

    Ok(json!({
        "targetMode": "worktree",
        "branch": materialized_branch,
        "worktreePath": wt_created_path,
        "associatedWorktreePath": wt_created_path,
        "associatedWorktreeBranch": materialized_branch,
        "associatedWorktreeRef": materialized_ref,
        "changesTransferred": moved,
        "conflictsDetected": false,
        "message": message,
    }))
}

fn uuid_short() -> String {
    crate::orchestration_engine::uuid_v4()
}

#[cfg(test)]
mod pr_content_generation_tests {
    use super::*;

    fn init_template_repo(tag: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!(
            "synara-pr-template-{tag}-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let git = |args: &[&str]| {
            let output = Command::new("git")
                .arg("-C")
                .arg(&dir)
                .args(args)
                .output()
                .unwrap();
            assert!(
                output.status.success(),
                "git {:?}: {}",
                args,
                String::from_utf8_lossy(&output.stderr)
            );
        };
        git(&["init", "-b", "main"]);
        git(&["config", "user.name", "PR Template Test"]);
        git(&["config", "user.email", "pr-template@example.test"]);
        dir
    }

    fn commit_all(dir: &Path) {
        let output = Command::new("git")
            .arg("-C")
            .arg(dir)
            .args(["add", "-A"])
            .output()
            .unwrap();
        assert!(output.status.success());
        let output = Command::new("git")
            .arg("-C")
            .arg(dir)
            .args(["commit", "-m", "seed"])
            .output()
            .unwrap();
        assert!(output.status.success());
    }

    #[test]
    fn commit_hook_progress_helpers_match_upstream_contract() {
        assert_eq!(sanitize_progress_text("  output  "), Some("output".to_string()));
        assert_eq!(sanitize_progress_text(" \n "), None);
        assert_eq!(
            sanitize_progress_text(&"x".repeat(501)).map(|value| value.chars().count()),
            Some(500)
        );
        assert_eq!(
            trace2_child_key(&json!({"child_id": 7})),
            Some("7".to_string())
        );
        assert_eq!(
            trace2_child_key(&json!({"hook_name": "pre-commit"})),
            Some("pre-commit".to_string())
        );

        let mut events = Vec::new();
        let mut starts = std::collections::HashMap::new();
        let mut current = None;
        {
            let mut emit = |kind: &str, extra: serde_json::Map<String, Value>| {
                events.push((kind.to_string(), Value::Object(extra)));
            };
            handle_trace2_hook_line(
                r#"{"event":"child_start","child_class":"hook","child_id":1,"hook_name":"pre-commit"}"#,
                &mut starts,
                &mut current,
                &mut emit,
            );
            assert_eq!(current.as_deref(), Some("pre-commit"));
            handle_trace2_hook_line(
                r#"{"event":"child_exit","child_class":"hook","child_id":1,"hook_name":"pre-commit","code":0}"#,
                &mut starts,
                &mut current,
                &mut emit,
            );
        }
        assert_eq!(events[0].0, "hook_started");
        assert_eq!(events[0].1.get("hookName").and_then(Value::as_str), Some("pre-commit"));
        assert_eq!(events[1].0, "hook_finished");
        assert_eq!(events[1].1.get("exitCode").and_then(Value::as_i64), Some(0));
        assert!(events[1].1.get("durationMs").and_then(Value::as_u64).is_some());
        assert_eq!(current, None);
    }

    #[test]
    fn pull_request_attribution_append_matches_upstream_contract() {
        assert_eq!(
            append_pull_request_attribution("Body text  "),
            format!("Body text\n\n{PULL_REQUEST_ATTRIBUTION_FOOTER}")
        );
        assert_eq!(
            append_pull_request_attribution("  \n"),
            PULL_REQUEST_ATTRIBUTION_FOOTER
        );
        for existing in [
            "Created with Synara",
            "created with [Synara](https://trysynara.com)",
            "Created with [Synara](http://www.trysynara.com/)",
        ] {
            let body = format!("Before\n{existing}\nAfter");
            assert_eq!(append_pull_request_attribution(&body), body);
        }
    }

    #[test]
    fn push_remote_and_restore_helpers_match_upstream_contract() {
        assert_eq!(parse_remote_names("zz
origin
a
"), vec!["a", "zz", "origin"]);
        assert_eq!(
            prioritize_remote_names(&["a".to_string(), "zz".to_string(), "origin".to_string()]),
            vec!["origin", "a", "zz"]
        );
        assert_eq!(prioritize_remote_names(&["a".to_string()]), vec!["a"]);

        let dir = init_template_repo("push-remote");
        std::fs::write(dir.join("app.txt"), "seed
").unwrap();
        commit_all(&dir);
        let cwd = dir.to_str().unwrap();
        let gitconfig = |args: &[&str]| {
            let output = Command::new("git").arg("-C").arg(&dir).args(args).output().unwrap();
            assert!(output.status.success(), "git {:?}: {}", args, String::from_utf8_lossy(&output.stderr));
        };
        gitconfig(&["config", "branch.feature.pushRemote", "fork"]);
        gitconfig(&["config", "remote.pushDefault", "upstream"]);
        assert_eq!(resolve_push_remote_name(cwd, "feature").as_deref(), Some("fork"));
        gitconfig(&["config", "--unset", "branch.feature.pushRemote"]);
        assert_eq!(resolve_push_remote_name(cwd, "feature").as_deref(), Some("upstream"));
        gitconfig(&["config", "--unset", "remote.pushDefault"]);
        assert_eq!(resolve_push_remote_name(cwd, "feature"), None);

        assert_eq!(resolve_base_branch_for_no_upstream(cwd, "feature").as_deref(), Some("main"));
        gitconfig(&["checkout", "-b", "feature"]);
        std::fs::write(dir.join("feature.txt"), "ahead
").unwrap();
        commit_all(&dir);
        assert_eq!(compute_ahead_count_against_base(cwd, "feature"), 1);

        gitconfig(&["remote", "add", "origin", "https://example.invalid/origin.git"]);
        gitconfig(&["remote", "add", "fork", "https://example.invalid/fork.git"]);
        let error = resolve_committed_head_restore_ref(cwd, Some("feature"), None).unwrap_err();
        assert!(error.0.contains("has no upstream and this repository has multiple remotes"));
        assert_eq!(
            resolve_committed_head_restore_ref(cwd, Some("feature"), Some("origin/feature")).unwrap(),
            Some("origin/feature".to_string())
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn prepare_commit_context_uses_mutation_capture_for_staging_and_diffs() {
        let dir = init_template_repo("commit-context");
        let cwd = dir.to_str().unwrap();
        std::fs::write(dir.join("a.txt"), "one\n").unwrap();
        std::fs::write(dir.join("b.txt"), "two\n").unwrap();

        let (summary, patch, _) = prepare_commit_context(cwd, &[]).unwrap().unwrap();
        assert!(summary.contains("a.txt"), "{summary}");
        assert!(summary.contains("b.txt"), "{summary}");
        assert!(patch.contains("+one"), "{patch}");

        assert!(stdout(cwd, &["diff", "--cached", "--name-only"], "git diff").unwrap().trim().is_empty());
        let selected = vec!["b.txt".to_string()];
        let (summary, patch, _) = prepare_commit_context(cwd, &selected).unwrap().unwrap();
        assert_eq!(summary, "A\tb.txt");
        assert!(!patch.contains("a.txt"), "{patch}");
        assert!(patch.contains("+two"), "{patch}");

        let error = prepare_commit_context(cwd, &["bad\0path".to_string()]).unwrap_err();
        assert!(error.0.contains("NUL"), "{}", error.0);

        let missing = std::env::temp_dir().join(format!(
            "synara-commit-context-missing-{}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&missing);
        let error = prepare_commit_context(missing.to_str().unwrap(), &[]).unwrap_err();
        assert!(error.0.contains("git add failed"), "{}", error.0);

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn prepare_commit_context_truncates_large_staged_patch() {
        let dir = init_template_repo("commit-context-truncate");
        let cwd = dir.to_str().unwrap();
        let big = format!("{}\n", "x".repeat(DEFAULT_MAX_OUTPUT_BYTES + 1_000));
        std::fs::write(dir.join("big.txt"), big).unwrap();

        let (summary, patch, _) = prepare_commit_context(cwd, &[]).unwrap().unwrap();
        assert_eq!(summary, "A\tbig.txt");
        assert_eq!(patch.len(), DEFAULT_MAX_OUTPUT_BYTES);
        assert!(patch.starts_with("diff --git a/big.txt b/big.txt"));

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn default_local_git_reads_are_bounded_to_default_max_output_bytes() {
        let dir = init_template_repo("bounded-read");
        let cwd = dir.to_string_lossy().to_string();
        let git = |args: &[&str]| {
            let output = Command::new("git").arg("-C").arg(&dir).args(args).output().unwrap();
            assert!(
                output.status.success(),
                "git {:?}: {}",
                args,
                String::from_utf8_lossy(&output.stderr)
            );
        };
        git(&["config", "test.small", "value"]);
        assert_eq!(read_config_nullable(&cwd, "test.small").as_deref(), Some("value"));

        let config_path = dir.join(".git").join("config");
        let mut config = std::fs::read_to_string(&config_path).unwrap();
        config.push_str("[test]\n\tlarge = ");
        config.push_str(&"x".repeat(DEFAULT_MAX_OUTPUT_BYTES + 1_000));
        config.push('\n');
        std::fs::write(&config_path, config).unwrap();

        let error = git_default_read_output(&cwd, &["config", "--get", "test.large"]).unwrap_err();
        assert!(
            error.0.contains("exceeded stdout buffer limit (1000000 bytes)"),
            "{}",
            error.0
        );
        assert_eq!(read_config_nullable(&cwd, "test.large"), None);

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn pr_template_detection_prefers_github_default_file() {
        let dir = init_template_repo("github-default");
        std::fs::create_dir_all(dir.join(".github")).unwrap();
        std::fs::write(
            dir.join(".github/pull_request_template.md"),
            "## Checklist\n<!-- hidden -->\n",
        )
        .unwrap();
        std::fs::write(dir.join("pull_request_template.md"), "root template\n").unwrap();
        commit_all(&dir);
        assert_eq!(
            detect_pr_template(dir.to_str().unwrap(), "HEAD").as_deref(),
            Some("## Checklist\n<!-- hidden -->")
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn pr_template_detection_reads_single_directory_template() {
        let dir = init_template_repo("directory");
        std::fs::create_dir_all(dir.join(".github/PULL_REQUEST_TEMPLATE")).unwrap();
        std::fs::write(
            dir.join(".github/PULL_REQUEST_TEMPLATE/change.md"),
            "## Directory template\n",
        )
        .unwrap();
        commit_all(&dir);
        assert_eq!(
            detect_pr_template(dir.to_str().unwrap(), "HEAD").as_deref(),
            Some("## Directory template")
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn pr_template_detection_rejects_multiple_nonempty_templates() {
        let dir = init_template_repo("ambiguous");
        std::fs::create_dir_all(dir.join(".github/PULL_REQUEST_TEMPLATE")).unwrap();
        std::fs::write(dir.join(".github/PULL_REQUEST_TEMPLATE/a.md"), "A\n").unwrap();
        std::fs::write(dir.join(".github/PULL_REQUEST_TEMPLATE/b.md"), "B\n").unwrap();
        commit_all(&dir);
        assert_eq!(detect_pr_template(dir.to_str().unwrap(), "HEAD"), None);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn pr_template_detection_validates_treeish_before_listing() {
        let dir = init_template_repo("treeish");
        std::fs::create_dir_all(dir.join(".github")).unwrap();
        std::fs::write(dir.join(".github/pull_request_template.md"), "template\n").unwrap();
        commit_all(&dir);
        let cwd = dir.to_str().unwrap();
        assert_eq!(detect_pr_template(cwd, "not-a-ref"), None);
        assert_eq!(detect_pr_template(cwd, "--help"), None);
        assert_eq!(
            detect_pr_template(cwd, "HEAD").as_deref(),
            Some("template")
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn pr_template_tree_entries_accept_only_lowercase_hex_object_ids() {
        let lowercase_40 = "a".repeat(40);
        let lowercase_64 = "0123456789abcdef".repeat(4);
        let uppercase_40 = "A".repeat(40);
        let uppercase_64 = format!("{}F", "b".repeat(63));
        let mixed_case = format!("{}{}", "a".repeat(39), "B");
        let short_oid = "a".repeat(39);
        let long_oid = "a".repeat(65);
        let non_hex = format!("{}g", "a".repeat(39));
        let output = format!(
            "100644 blob {lowercase_40}\ttemplate.md\0\
             040000 tree {lowercase_64}\tsubdir\0\
             100644 blob {uppercase_40}\tupper.md\0\
             040000 tree {uppercase_64}\tupper64\0\
             100644 blob {mixed_case}\tmixed.md\0\
             100644 blob {short_oid}\tshort.md\0\
             100644 blob {long_oid}\tlong.md\0\
             100644 blob {non_hex}\tnonhex.md\0\
             100644 commit {lowercase_40}\tcommit.md\0\
             100644 blob {lowercase_40} no-tab\0"
        );

        let entries = parse_git_tree_entries(output.as_bytes());
        assert_eq!(entries.len(), 2);
        assert_eq!(entries[0].mode, "100644");
        assert_eq!(entries[0].entry_type, "blob");
        assert_eq!(entries[0].object_id, lowercase_40);
        assert_eq!(entries[0].name, "template.md");
        assert_eq!(entries[1].mode, "040000");
        assert_eq!(entries[1].entry_type, "tree");
        assert_eq!(entries[1].object_id, lowercase_64);
        assert_eq!(entries[1].name, "subdir");
    }

    #[test]
    fn pr_template_detection_skips_oversized_template_blobs() {
        let dir = init_template_repo("oversized-blob");
        std::fs::create_dir_all(dir.join(".github/PULL_REQUEST_TEMPLATE")).unwrap();
        std::fs::write(
            dir.join(".github/PULL_REQUEST_TEMPLATE/a-valid.md"),
            "valid\n",
        )
        .unwrap();
        std::fs::write(
            dir.join(".github/PULL_REQUEST_TEMPLATE/z-too-large.md"),
            "x".repeat(120_000),
        )
        .unwrap();
        commit_all(&dir);
        assert_eq!(
            detect_pr_template(dir.to_str().unwrap(), "HEAD").as_deref(),
            Some("valid")
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn pr_template_detection_rejects_oversized_single_template() {
        let dir = init_template_repo("oversized-single");
        std::fs::create_dir_all(dir.join(".github")).unwrap();
        std::fs::write(
            dir.join(".github/pull_request_template.md"),
            "x".repeat(120_000),
        )
        .unwrap();
        commit_all(&dir);
        assert_eq!(detect_pr_template(dir.to_str().unwrap(), "HEAD"), None);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn pr_template_detection_ambiguous_github_default_stops_root_fallback() {
        let dir = init_template_repo("github-ambiguous");
        std::fs::create_dir_all(dir.join(".github")).unwrap();
        std::fs::write(dir.join(".github/pull_request_template.md"), "markdown template
").unwrap();
        std::fs::write(dir.join(".github/pull_request_template.txt"), "text template
").unwrap();
        std::fs::write(dir.join("pull_request_template.md"), "root template
").unwrap();
        commit_all(&dir);
        assert_eq!(detect_pr_template(dir.to_str().unwrap(), "HEAD"), None);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn range_context_reads_commit_stat_and_patch() {
        let dir = init_template_repo("range");
        std::fs::write(dir.join("app.txt"), "one\n").unwrap();
        commit_all(&dir);
        std::fs::write(dir.join("app.txt"), "one\ntwo\n").unwrap();
        commit_all(&dir);
        let (commits, stat, patch) = read_range_context(dir.to_str().unwrap(), "HEAD~1").unwrap();
        assert!(commits.contains("seed"));
        assert!(stat.contains("app.txt"));
        assert!(patch.contains("+two"));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn github_remote_repository_parsing_matches_upstream_contract() {
        assert_eq!(
            parse_github_repository_name_with_owner_from_remote_url(Some(
                "git@github.com:Owner/repo.git"
            ))
            .as_deref(),
            Some("Owner/repo")
        );
        assert_eq!(
            parse_github_repository_name_with_owner_from_remote_url(Some(
                "https://github.com/Owner/re.po/"
            ))
            .as_deref(),
            Some("Owner/re.po")
        );
        assert_eq!(
            parse_github_repository_name_with_owner_from_remote_url(Some(
                "https://example.com/Owner/repo.git"
            )),
            None
        );
        assert_eq!(
            parse_github_repository_name_with_owner_from_remote_url(Some(
                "https://github.com/Owner//repo.git"
            )),
            None
        );
    }

    #[test]
    fn branch_head_context_matches_upstream_selector_order() {
        let dir = init_template_repo("head-context");
        std::fs::write(dir.join("app.txt"), "one\n").unwrap();
        commit_all(&dir);
        let configure = |key: &str, value: &str| {
            let output = Command::new("git")
                .arg("-C")
                .arg(&dir)
                .args(["config", key, value])
                .output()
                .unwrap();
            assert!(output.status.success());
        };
        configure("remote.origin.url", "https://github.com/Owner/repo.git");
        configure("branch.local-feature.remote", "origin");
        let cwd = dir.to_str().unwrap();
        let context = resolve_branch_head_context(cwd, "local-feature", Some("origin/remote-feature"));
        assert!(!context.is_cross_repository);
        assert_eq!(context.head_branch, "remote-feature");
        assert_eq!(context.preferred_head_selector, "remote-feature");
        assert_eq!(
            context.head_selectors,
            vec![
                "local-feature",
                "remote-feature",
                "Owner:remote-feature",
                "origin:remote-feature",
            ]
        );

        configure("remote.upstream.url", "git@github.com:ForkOwner/repo.git");
        configure("branch.local-feature.remote", "upstream");
        let cross = resolve_branch_head_context(cwd, "local-feature", Some("upstream/remote-feature"));
        assert!(cross.is_cross_repository);
        assert_eq!(cross.preferred_head_selector, "ForkOwner:remote-feature");
        assert_eq!(
            cross.head_selectors,
            vec![
                "ForkOwner:remote-feature",
                "upstream:remote-feature",
                "remote-feature",
                "local-feature",
            ]
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn pull_request_candidate_matching_uses_inferred_remote_identity() {
        let context = BranchHeadContext {
            local_branch: "local-feature".to_string(),
            head_branch: "remote-feature".to_string(),
            head_selectors: vec![],
            preferred_head_selector: "remote-feature".to_string(),
            remote_name: Some("origin".to_string()),
            head_repository_name_with_owner: Some("Owner/repo".to_string()),
            head_repository_owner_login: Some("Owner".to_string()),
            is_cross_repository: false,
        };
        let candidate = PullRequestCandidate {
            number: 42,
            title: "Title".to_string(),
            url: "https://github.com/Owner/repo/pull/42".to_string(),
            base_ref_name: "main".to_string(),
            head_ref_name: "remote-feature".to_string(),
            state: "open".to_string(),
            is_cross_repository: Some(false),
            head_repository_name_with_owner: Some("owner/repo".to_string()),
            head_repository_owner_login: None,
        };
        assert!(matches_branch_head_context(&candidate, &context));
        let mut wrong = candidate.clone();
        wrong.head_repository_name_with_owner = Some("Owner/other".to_string());
        assert!(!matches_branch_head_context(&wrong, &context));
        let mut cross = candidate.clone();
        cross.is_cross_repository = Some(true);
        assert!(!matches_branch_head_context(&cross, &context));
    }

    #[test]
    fn selector_inference_supplies_missing_cross_repository_identity() {
        let context = BranchHeadContext {
            local_branch: "local-feature".to_string(),
            head_branch: "remote-feature".to_string(),
            head_selectors: vec![],
            preferred_head_selector: "ForkOwner:remote-feature".to_string(),
            remote_name: Some("upstream".to_string()),
            head_repository_name_with_owner: Some("ForkOwner/repo".to_string()),
            head_repository_owner_login: Some("ForkOwner".to_string()),
            is_cross_repository: true,
        };
        let candidate = PullRequestCandidate {
            number: 42,
            title: "Title".to_string(),
            url: "https://github.com/ForkOwner/repo/pull/42".to_string(),
            base_ref_name: "main".to_string(),
            head_ref_name: "remote-feature".to_string(),
            state: "open".to_string(),
            is_cross_repository: None,
            head_repository_name_with_owner: None,
            head_repository_owner_login: None,
        };
        let owner_inferred = infer_head_remote_info_from_selector("ForkOwner:remote-feature", &context);
        let owner_candidate = with_inferred_head_remote_info(candidate.clone(), &owner_inferred);
        assert_eq!(owner_candidate.is_cross_repository, Some(true));
        assert_eq!(owner_candidate.head_repository_owner_login.as_deref(), Some("ForkOwner"));
        assert!(matches_branch_head_context(&owner_candidate, &context));

        let alias_inferred = infer_head_remote_info_from_selector("upstream:remote-feature", &context);
        let alias_candidate = with_inferred_head_remote_info(candidate, &alias_inferred);
        assert_eq!(alias_candidate.head_repository_name_with_owner.as_deref(), Some("ForkOwner/repo"));
        assert!(matches_branch_head_context(&alias_candidate, &context));
    }

    #[test]
    fn duplicate_error_url_extraction_and_detection_match_upstream() {
        let message = "gh: a pull request for branch feature already exists: https://github.com/Owner/repo/pull/42";
        assert!(is_pull_request_already_exists_error(message));
        assert_eq!(
            extract_pull_request_url_from_error(message).as_deref(),
            Some("https://github.com/Owner/repo/pull/42")
        );
        assert!(!is_pull_request_already_exists_error("validation failed"));
    }
}

#[cfg(test)]
mod commit_generation_tests {
    use super::*;

    #[test]
    fn custom_commit_message_splits_subject_and_body() {
        assert_eq!(
            parse_custom_commit_message("Fix OAuth race\n\n- handle retries\n"),
            Some(("Fix OAuth race".to_string(), "- handle retries".to_string()))
        );
        assert_eq!(
            parse_custom_commit_message("\nbody only"),
            Some(("body only".to_string(), String::new()))
        );
        assert_eq!(
            parse_custom_commit_message("subject only"),
            Some(("subject only".to_string(), String::new()))
        );
    }

    #[test]
    fn fallback_commit_subject_matches_upstream_cases() {
        assert_eq!(
            derive_fallback_commit_subject("A\tsrc/new.rs"),
            "Add new.rs"
        );
        assert_eq!(derive_fallback_commit_subject("D\told.rs"), "Remove old.rs");
        assert_eq!(
            derive_fallback_commit_subject("R100\told.rs\tnew.rs"),
            "Rename new.rs"
        );
        assert_eq!(
            derive_fallback_commit_subject("M\tsrc/lib.rs"),
            "Update lib.rs"
        );
        assert_eq!(
            derive_fallback_commit_subject("M\tsrc/a.rs\nA\tsrc/b.rs"),
            "Update src files"
        );
        assert_eq!(
            derive_fallback_commit_subject("M\tsrc/a.rs\nA\tweb/b.ts"),
            "Update project files"
        );
    }

    #[test]
    fn auto_feature_branch_resolution_matches_shared_collision_contract() {
        let existing = vec!["feature/foo".to_string()];
        assert_eq!(
            resolve_auto_feature_branch_name(&existing, Some("feature/foo")),
            "feature/foo-2"
        );
        let existing = vec!["feature".to_string()];
        assert_eq!(
            resolve_auto_feature_branch_name(&existing, Some("feature/foo")),
            "feature-2/foo"
        );
        let existing = vec!["feature/foo/bar".to_string()];
        assert_eq!(
            resolve_auto_feature_branch_name(&existing, Some("feature/foo")),
            "feature/foo-2"
        );
        assert_eq!(
            resolve_auto_feature_branch_name(&[], Some("Fix OAuth Callback!")),
            "feature/fix-oauth-callback"
        );
    }

    #[test]
    fn fallback_suggestion_includes_sanitized_feature_branch() {
        let suggestion = fallback_commit_suggestion("M\tsrc/lib.rs", true);
        assert_eq!(suggestion.subject, "Update lib.rs");
        assert_eq!(suggestion.body, "");
        assert_eq!(
            suggestion.branch.as_deref(),
            Some("feature/update-lib-rs")
        );
    }
}
#[cfg(test)]
mod worktree_link_tests {
    use super::*;
    use std::process::Command;

    fn temp_repo(tag: &str) -> PathBuf {
        let unique = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_nanos())
            .unwrap_or(0);
        let dir = std::env::temp_dir().join(format!(
            "synara-wtl-{tag}-{}-{unique}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let run = |args: &[&str]| {
            let out = Command::new("git")
                .arg("-C")
                .arg(&dir)
                .args(args)
                .output()
                .unwrap();
            assert!(
                out.status.success(),
                "git {:?}: {}",
                args,
                String::from_utf8_lossy(&out.stderr)
            );
        };
        run(&["init", "-q"]);
        run(&["config", "user.email", "test@test"]);
        run(&["config", "user.name", "Test"]);
        std::fs::write(dir.join("a.txt"), "one").unwrap();
        std::fs::write(dir.join(".gitignore"), "vendor/\n.env\n").unwrap();
        run(&["add", "."]);
        run(&["commit", "-q", "-m", "init"]);
        dir
    }

    #[test]
    fn plan_separates_copy_and_link_with_copy_winning_overlap() {
        let dir = temp_repo("plan");
        std::fs::write(dir.join("untracked.txt"), "u").unwrap();
        std::fs::write(dir.join(".env"), "secret").unwrap();
        std::fs::create_dir_all(dir.join("vendor/sdk")).unwrap();
        std::fs::write(dir.join("vendor/sdk/lib.a"), "bin").unwrap();
        std::fs::write(dir.join(".worktreeinclude"), ".env\n").unwrap();
        std::fs::write(dir.join(".worktreelink"), "vendor\n").unwrap();

        let (copy, link) =
            worktree_transfer_plan(dir.to_str().unwrap(), Some(DEFAULT_GIT_TIMEOUT)).unwrap();
        assert!(copy.iter().any(|p| p == "untracked.txt"));
        assert!(copy.iter().any(|p| p == ".env"));
        assert_eq!(link, vec!["vendor".to_string()]);

        // overlap: once any copied path lives inside a link candidate, the
        // whole entry is copied instead — upstream copy-wins semantics
        std::fs::write(dir.join(".worktreeinclude"), ".env\nvendor/sdk/lib.a\n").unwrap();
        let (_c, link3) =
            worktree_transfer_plan(dir.to_str().unwrap(), Some(DEFAULT_GIT_TIMEOUT)).unwrap();
        assert!(link3.is_empty(), "copy inside the tree wins: {link3:?}");
        // when the whole directory is included, the link entry disappears entirely
        std::fs::write(dir.join(".worktreeinclude"), "vendor\n").unwrap();
        // .gitignore ignores vendor/, so git ls-files --exclude-from=.worktreeinclude
        // with exact "vendor" pattern matches it as a whole directory worth copying
        let (copy4, link4) =
            worktree_transfer_plan(dir.to_str().unwrap(), Some(DEFAULT_GIT_TIMEOUT)).unwrap();
        assert!(copy4.iter().any(|p| p.starts_with("vendor")));
        assert!(link4.is_empty(), "copy claims the whole tree: {link4:?}");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn transfer_reads_capture_without_timeout_and_surface_ls_files_failures() {
        let dir = temp_repo("transfer-none");
        std::fs::write(dir.join("untracked.txt"), "u").unwrap();
        let (copy, link) = worktree_transfer_plan(dir.to_str().unwrap(), None).unwrap();
        assert!(copy.iter().any(|p| p == "untracked.txt"));
        assert!(link.is_empty());
        let _ = std::fs::remove_dir_all(&dir);

        let missing =
            std::env::temp_dir().join(format!("synara-wtp-missing-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&missing);
        let error = worktree_transfer_plan(missing.to_str().unwrap(), None).unwrap_err();
        assert!(
            error
                .0
                .starts_with("Git command failed in GitCore.listWorktreeTransferPaths.untracked: "),
            "{}",
            error.0
        );
    }

    #[test]
    fn copy_checkout_changes_applies_patch_and_surfaces_apply_failures() {
        let dir = temp_repo("apply");
        let wt = std::env::temp_dir().join(format!(
            "synara-wtl-apply-wt-{}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&wt);
        let out = Command::new("git")
            .arg("-C")
            .arg(&dir)
            .args(["worktree", "add", "--detach"])
            .arg(&wt)
            .arg("HEAD")
            .output()
            .unwrap();
        assert!(out.status.success(), "worktree add: {}", String::from_utf8_lossy(&out.stderr));

        std::fs::write(dir.join("a.txt"), "changed").unwrap();
        copy_checkout_changes(dir.to_str().unwrap(), wt.to_str().unwrap()).unwrap();
        assert_eq!(std::fs::read_to_string(wt.join("a.txt")).unwrap(), "changed");

        let _ = std::fs::remove_dir_all(&wt);
        let out = Command::new("git")
            .arg("-C")
            .arg(&dir)
            .args(["worktree", "prune"])
            .output()
            .unwrap();
        assert!(
            out.status.success(),
            "worktree prune: {}",
            String::from_utf8_lossy(&out.stderr)
        );
        let out = Command::new("git")
            .arg("-C")
            .arg(&dir)
            .args(["worktree", "add", "--detach"])
            .arg(&wt)
            .arg("HEAD")
            .output()
            .unwrap();
        assert!(out.status.success(), "worktree add: {}", String::from_utf8_lossy(&out.stderr));
        std::fs::write(wt.join("a.txt"), "conflicting").unwrap();
        let error = copy_checkout_changes(dir.to_str().unwrap(), wt.to_str().unwrap()).unwrap_err();
        assert!(
            error
                .0
                .starts_with("Git command failed in GitCore.copyCheckoutChanges.apply: git apply --whitespace=nowarn "),
            "{}",
            error.0
        );

        let _ = std::fs::remove_dir_all(&dir);
        let _ = std::fs::remove_dir_all(&wt);
    }

    #[cfg(unix)]
    #[test]
    fn link_creates_symlink_and_detach_removes_only_the_link() {
        let dir = temp_repo("link");
        std::fs::create_dir_all(dir.join("vendor")).unwrap();
        std::fs::write(dir.join("vendor/lib.a"), "bin").unwrap();
        std::fs::write(dir.join(".worktreelink"), "vendor\n").unwrap();

        let wt = std::env::temp_dir().join(format!(
            "synara-wtl-wt-{}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&wt);
        std::fs::create_dir_all(&wt).unwrap();
        let init = Command::new("git")
            .arg("-C")
            .arg(&wt)
            .args(["init", "-q"])
            .output()
            .unwrap();
        assert!(init.status.success());
        std::fs::write(wt.join(".worktreelink"), "vendor\n").unwrap();

        let outcome = link_worktree_path(&dir.join("vendor"), &wt.join("vendor")).unwrap();
        assert_eq!(outcome, "linked");
        let meta = std::fs::symlink_metadata(wt.join("vendor")).unwrap();
        assert!(meta.file_type().is_symlink());
        // reads through the link reach the shared target
        assert_eq!(
            std::fs::read_to_string(wt.join("vendor/lib.a")).unwrap(),
            "bin"
        );

        detach_worktree_links(wt.to_str().unwrap());
        assert!(std::fs::symlink_metadata(wt.join("vendor")).is_err());
        // the shared target survives
        assert!(dir.join("vendor/lib.a").exists());
        let _ = std::fs::remove_dir_all(&dir);
        let _ = std::fs::remove_dir_all(&wt);
    }

    #[cfg(unix)]
    #[test]
    fn symlinked_source_is_repointed_not_chained() {
        let dir = temp_repo("chain");
        std::fs::create_dir_all(dir.join("real-sdk")).unwrap();
        std::fs::write(dir.join("real-sdk/lib.a"), "bin").unwrap();
        std::os::unix::fs::symlink(dir.join("real-sdk"), dir.join("vendor")).unwrap();

        let wt = std::env::temp_dir().join(format!(
            "synara-wtl-chain-{}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&wt);
        std::fs::create_dir_all(&wt).unwrap();

        link_worktree_path(&dir.join("vendor"), &wt.join("vendor")).unwrap();
        let target = std::fs::read_link(wt.join("vendor")).unwrap();
        // points at the real directory, not at the source symlink
        assert_eq!(target, dir.join("real-sdk"));
        let _ = std::fs::remove_dir_all(&dir);
        let _ = std::fs::remove_dir_all(&wt);
    }

    #[cfg(unix)]
    #[test]
    fn managed_marker_is_written_and_drives_detach() {
        let dir = temp_repo("marker");
        std::fs::create_dir_all(dir.join("vendor")).unwrap();
        std::fs::write(dir.join("vendor/lib.a"), "bin").unwrap();
        std::fs::write(dir.join(".worktreelink"), "vendor\n").unwrap();

        let wt = std::env::temp_dir().join(format!(
            "synara-wtl-marker-wt-{}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&wt);
        let out = Command::new("git")
            .arg("-C")
            .arg(&dir)
            .args(["worktree", "add", "--detach"])
            .arg(&wt)
            .arg("HEAD")
            .output()
            .unwrap();
        assert!(out.status.success());

        copy_checkout_changes(dir.to_str().unwrap(), wt.to_str().unwrap()).unwrap();

        // marker written into the worktree git dir
        let managed = read_managed_worktree_links(wt.to_str().unwrap());
        assert_eq!(managed.len(), 1);
        assert_eq!(managed[0].0, "vendor");
        assert_eq!(managed[0].1, "dir");

        // deleting the pattern file must not lose the links: detach still
        // removes the symlink, protecting the shared target
        let _ = std::fs::remove_file(wt.join(".worktreelink"));
        detach_worktree_links(wt.to_str().unwrap()).unwrap();
        assert!(std::fs::symlink_metadata(wt.join("vendor")).is_err());
        assert!(dir.join("vendor/lib.a").exists());

        let out = Command::new("git")
            .arg("-C")
            .arg(&dir)
            .args(["worktree", "remove", "--force"])
            .arg(&wt)
            .output()
            .unwrap();
        assert!(out.status.success(), "remove: {}", String::from_utf8_lossy(&out.stderr));
        assert!(dir.join("vendor/lib.a").exists());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[cfg(unix)]
    #[test]
    fn failed_transfer_rolls_back_created_links() {
        let dir = temp_repo("rollback");
        std::fs::create_dir_all(dir.join("vendor")).unwrap();
        std::fs::write(dir.join("vendor/lib.a"), "bin").unwrap();
        std::fs::write(dir.join(".worktreelink"), "vendor\nvendor2\n").unwrap();
        std::fs::create_dir_all(dir.join("vendor2")).unwrap();
        std::fs::write(dir.join("vendor2/lib.b"), "bin").unwrap();
        // untracked file that already exists in the target forces a copy error
        std::fs::write(dir.join("clash.txt"), "u").unwrap();

        let wt = std::env::temp_dir().join(format!(
            "synara-wtl-rb-wt-{}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&wt);
        let out = Command::new("git")
            .arg("-C")
            .arg(&dir)
            .args(["worktree", "add", "--detach"])
            .arg(&wt)
            .arg("HEAD")
            .output()
            .unwrap();
        assert!(out.status.success());
        // pre-create the clashing untracked file so the copy step errors out
        std::fs::write(wt.join("clash.txt"), "conflict").unwrap();

        let result = copy_checkout_changes(dir.to_str().unwrap(), wt.to_str().unwrap());
        assert!(result.is_err());
        // nothing linked or copied survives the rollback
        assert!(std::fs::symlink_metadata(wt.join("vendor")).is_err());
        assert!(std::fs::symlink_metadata(wt.join("vendor2")).is_err());
        // the shared source is untouched
        assert!(dir.join("vendor/lib.a").exists());
        assert!(dir.join("vendor2/lib.b").exists());
        let _ = std::fs::remove_dir_all(&dir);
        let _ = std::fs::remove_dir_all(&wt);
    }

    #[cfg(unix)]
    #[test]
    fn copy_checkout_changes_links_shared_paths_into_worktree() {
        let dir = temp_repo("e2e");
        std::fs::create_dir_all(dir.join("vendor")).unwrap();
        std::fs::write(dir.join("vendor/lib.a"), "bin").unwrap();
        std::fs::write(dir.join(".worktreelink"), "vendor\n").unwrap();
        std::fs::write(dir.join("untracked.txt"), "u").unwrap();

        // create a real git worktree to copy into
        let wt = std::env::temp_dir().join(format!(
            "synara-wtl-e2e-wt-{}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&wt);
        let out = Command::new("git")
            .arg("-C")
            .arg(&dir)
            .args(["worktree", "add", "--detach"])
            .arg(&wt)
            .arg("HEAD")
            .output()
            .unwrap();
        assert!(out.status.success(), "worktree add: {}", String::from_utf8_lossy(&out.stderr));

        copy_checkout_changes(dir.to_str().unwrap(), wt.to_str().unwrap()).unwrap();
        // untracked file copied
        assert!(wt.join("untracked.txt").is_file());
        assert!(!std::fs::symlink_metadata(wt.join("untracked.txt"))
            .unwrap()
            .file_type()
            .is_symlink());
        // vendor linked
        let meta = std::fs::symlink_metadata(wt.join("vendor")).unwrap();
        assert!(meta.file_type().is_symlink());

        // removal path: detach first, then git worktree remove leaves the target intact
        detach_worktree_links(wt.to_str().unwrap());
        let out = Command::new("git")
            .arg("-C")
            .arg(&dir)
            .args(["worktree", "remove", "--force"])
            .arg(&wt)
            .output()
            .unwrap();
        assert!(out.status.success(), "remove: {}", String::from_utf8_lossy(&out.stderr));
        assert!(dir.join("vendor/lib.a").exists());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn detached_worktree_creation_rolls_back_branch_on_add_failure() {
        let dir = temp_repo("detached");
        let cwd = dir.to_str().unwrap();
        let wt = std::env::temp_dir().join(format!(
            "synara-detached-wt-{}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&wt);

        let mut events = Vec::new();
        let result = create_detached_worktree_streaming(
            cwd,
            &json!({
                "ref": "HEAD",
                "path": wt.to_string_lossy(),
                "newBranch": "synara/test-detached",
            }),
            &mut |event| events.push(event),
        )
        .unwrap();
        assert_eq!(result["worktree"]["path"], wt.to_string_lossy().as_ref());
        assert_eq!(result["worktree"]["branch"], "synara/test-detached");
        assert!(wt.join("a.txt").is_file());
        assert!(events
            .iter()
            .any(|event| event["kind"] == "phase_started" && event["phase"] == "branch"));
        assert!(events
            .iter()
            .any(|event| event["kind"] == "phase_started" && event["phase"] == "worktree"));
        assert_eq!(events.last().unwrap()["kind"], "completed");

        let remove = git_mutation_output(
            cwd,
            &["worktree", "remove", "--force", wt.to_str().unwrap()],
        )
        .unwrap();
        assert!(remove.succeeded(), "{}", remove.stderr);
        let delete =
            git_mutation_output(cwd, &["branch", "-D", "synara/test-detached"]).unwrap();
        assert!(delete.succeeded(), "{}", delete.stderr);
        let _ = std::fs::remove_dir_all(&wt);

        // A plain file at the target path makes `worktree add` fail after the
        // branch is created; the rollback deletes the pre-created branch.
        let blocked = dir.join("blocked-path");
        std::fs::write(&blocked, "not a directory").unwrap();
        let error = create_detached_worktree_streaming(
            cwd,
            &json!({
                "ref": "HEAD",
                "path": blocked.to_string_lossy(),
                "newBranch": "synara/rollback-detached",
            }),
            &mut |_| {},
        )
        .unwrap_err();
        assert!(
            error
                .0
                .starts_with("Git command failed in GitCore.createDetachedWorktree: git "),
            "{}",
            error.0
        );
        assert!(error.0.contains("worktree add"), "{}", error.0);
        let branches =
            stdout(cwd, &["branch", "--list", "synara/rollback-detached"], "git").unwrap();
        assert!(branches.trim().is_empty(), "branch was not rolled back: {branches}");

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn worktree_domain_handlers_use_bounded_mutation_capture() {
        let dir = temp_repo("domain-wt");
        let cwd = dir.to_str().unwrap();
        let wt = std::env::temp_dir().join(format!(
            "synara-domain-wt-{}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&wt);
        let created = crate::git_domain::handle(
            "git.createWorktree",
            &json!({
                "cwd": cwd,
                "branch": "HEAD",
                "newBranch": "synara/deadbeef",
                "path": wt.to_string_lossy(),
            }),
        )
        .unwrap()
        .unwrap();
        assert_eq!(created["worktree"]["path"], wt.to_string_lossy().as_ref());
        assert_eq!(created["worktree"]["branch"], "synara/deadbeef");
        assert!(wt.join("a.txt").is_file());

        let removed = crate::git_domain::handle(
            "git.removeWorktree",
            &json!({
                "cwd": cwd,
                "path": wt.to_string_lossy(),
                "force": true,
                "reclaimTemporaryBranch": true,
            }),
        )
        .unwrap();
        assert!(removed.is_none());
        assert!(!wt.exists());
        let branches = stdout(cwd, &["branch", "--list", "synara/deadbeef"], "git").unwrap();
        assert!(branches.trim().is_empty(), "branch was not reclaimed: {branches}");

        let blocked = dir.join("blocked");
        std::fs::write(&blocked, "file").unwrap();
        let error = crate::git_domain::handle(
            "git.createWorktree",
            &json!({"cwd": cwd, "branch": "HEAD", "path": blocked.to_string_lossy()}),
        )
        .unwrap_err();
        assert!(error.0.contains("git worktree add failed"), "{}", error.0);

        let _ = std::fs::remove_dir_all(&dir);
    }
}

#[cfg(test)]
mod push_fetch_branch_tests {
    use super::*;

    fn temp_path(tag: &str) -> PathBuf {
        let unique = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_nanos())
            .unwrap_or(0);
        let dir = std::env::temp_dir().join(format!(
            "synara-pfb-{tag}-{}-{unique}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    fn git(dir: &Path, args: &[&str]) -> String {
        let output = Command::new("git")
            .arg("-C")
            .arg(dir)
            .args(args)
            .output()
            .unwrap();
        assert!(
            output.status.success(),
            "git {:?}: {}",
            args,
            String::from_utf8_lossy(&output.stderr)
        );
        String::from_utf8_lossy(&output.stdout).to_string()
    }

    fn init_repo(tag: &str) -> PathBuf {
        let dir = temp_path(tag);
        git(&dir, &["init", "-q", "-b", "main"]);
        git(&dir, &["config", "user.name", "Push Fetch Test"]);
        git(&dir, &["config", "user.email", "pfb@example.test"]);
        std::fs::write(dir.join("a.txt"), "one\n").unwrap();
        git(&dir, &["add", "-A"]);
        git(&dir, &["commit", "-q", "-m", "seed"]);
        dir
    }

    fn init_bare(tag: &str) -> PathBuf {
        let dir = temp_path(tag);
        git(&dir, &["init", "-q", "--bare", "-b", "main"]);
        dir
    }

    #[test]
    fn selected_commit_preserves_other_staged_work_and_literal_paths() {
        let repo = init_repo("selected");
        std::fs::write(repo.join("a.txt"), "staged").unwrap();
        git(&repo, &["add", "a.txt"]);
        std::fs::write(repo.join("a.txt"), "unstaged").unwrap();
        std::fs::write(repo.join("[x].txt"), "selected").unwrap();
        std::fs::write(repo.join("x.txt"), "unselected").unwrap();
        run_stacked_action(repo.to_str().unwrap(), &json!({
            "action":"commit", "commitMessage":"Only one", "filePaths":["[x].txt"]
        })).unwrap();
        assert_eq!(git(&repo, &["show", "HEAD:[x].txt"]), "selected");
        assert_eq!(git(&repo, &["show", ":a.txt"]), "staged");
        assert_eq!(git(&repo, &["show", "HEAD:a.txt"]).trim(), "one");
        assert_eq!(std::fs::read_to_string(repo.join("a.txt")).unwrap(), "unstaged");
        assert_eq!(git(&repo, &["ls-files", "--others"]).trim(), "x.txt");
        std::fs::remove_dir_all(repo).unwrap();
    }

    #[test]
    fn push_current_branch_uses_mutation_capture_and_preserves_remote_errors() {
        let repo = init_repo("push");
        let bare = init_bare("push-remote");
        let missing_parent = temp_path("push-missing");
        let missing = missing_parent.join("absent");
        let cwd = repo.to_str().unwrap();
        git(&repo, &["remote", "add", "origin", bare.to_str().unwrap()]);

        let first = push_current_branch(cwd, None).unwrap();
        assert_eq!(first["status"], "pushed");
        assert_eq!(first["branch"], "main");
        assert_eq!(first["upstreamBranch"], "origin/main");
        assert_eq!(first["setUpstream"], true);
        git(&bare, &["rev-parse", "--verify", "refs/heads/main"]);

        std::fs::write(repo.join("b.txt"), "two\n").unwrap();
        git(&repo, &["add", "-A"]);
        git(&repo, &["commit", "-q", "-m", "next"]);
        let second = push_current_branch(cwd, None).unwrap();
        assert_eq!(second["status"], "pushed");
        assert_eq!(second["setUpstream"], false);
        assert_eq!(second["upstreamBranch"], "origin/main");
        let local_head = git(&repo, &["rev-parse", "HEAD"]).trim().to_string();
        assert_eq!(
            git(&bare, &["rev-parse", "refs/heads/main"]).trim(),
            local_head
        );

        git(
            &repo,
            &["remote", "set-url", "origin", missing.to_str().unwrap()],
        );
        std::fs::write(repo.join("c.txt"), "three\n").unwrap();
        git(&repo, &["add", "-A"]);
        git(&repo, &["commit", "-q", "-m", "failing"]);
        let error = push_current_branch(cwd, None).unwrap_err();
        assert!(
            error.0.contains("does not appear to be a git repository"),
            "{}",
            error.0
        );
        assert!(!error.0.starts_with("git push failed:"), "{}", error.0);
        assert!(!error.0.contains("exceeded"), "{}", error.0);

        let fallback =
            git_mutation(cwd, &["config", "--get", "push.test.missing"], "mutation failed")
                .unwrap_err();
        assert_eq!(fallback.0, "mutation failed");

        let _ = std::fs::remove_dir_all(&repo);
        let _ = std::fs::remove_dir_all(&bare);
        let _ = std::fs::remove_dir_all(&missing_parent);
    }

    #[test]
    fn fetch_and_upstream_branch_helpers_capture_errors_and_apply_refs() {
        let repo = init_repo("fetch");
        let bare = init_bare("fetch-remote");
        let cwd = repo.to_str().unwrap();
        git(&repo, &["remote", "add", "origin", bare.to_str().unwrap()]);
        git(&repo, &["push", "-q", "-u", "origin", "main"]);

        git(&repo, &["checkout", "-q", "-b", "feature"]);
        std::fs::write(repo.join("feature.txt"), "feature\n").unwrap();
        git(&repo, &["add", "-A"]);
        git(&repo, &["commit", "-q", "-m", "feature"]);
        git(&repo, &["push", "-q", "-u", "origin", "feature"]);
        let feature_sha = git(&repo, &["rev-parse", "HEAD"]).trim().to_string();
        git(&repo, &["checkout", "-q", "main"]);
        git(&bare, &["update-ref", "refs/pull/42/head", &feature_sha]);

        fetch_pr_branch(cwd, 42, "pr-42").unwrap();
        assert_eq!(
            git(&repo, &["rev-parse", "refs/heads/pr-42"]).trim(),
            feature_sha
        );
        let error = fetch_pr_branch(cwd, 999, "pr-999").unwrap_err();
        assert!(
            error.0.starts_with("git fetch pull request branch failed: "),
            "{}",
            error.0
        );
        assert!(error.0.contains("999"), "{}", error.0);

        fetch_remote_branch(cwd, "origin", "feature", "feature-copy").unwrap();
        assert_eq!(
            git(&repo, &["rev-parse", "refs/heads/feature-copy"]).trim(),
            feature_sha
        );
        fetch_remote_branch(cwd, "origin", "feature", "feature-copy").unwrap();
        set_branch_upstream(cwd, "feature-copy", "origin", "feature").unwrap();
        assert_eq!(
            git(&repo, &["config", "--get", "branch.feature-copy.merge"]).trim(),
            "refs/heads/feature"
        );

        let error = fetch_remote_branch(cwd, "origin", "missing", "missing-copy").unwrap_err();
        assert!(
            error.0.starts_with("git fetch remote branch failed: "),
            "{}",
            error.0
        );
        assert!(error.0.contains("missing"), "{}", error.0);

        let error = set_branch_upstream(cwd, "feature-copy", "origin", "missing").unwrap_err();
        assert!(
            error.0.starts_with("git branch --set-upstream-to: "),
            "{}",
            error.0
        );

        git(&repo, &["branch", "restore-me"]);
        git(&repo, &["push", "-q", "origin", "restore-me"]);
        let restore_sha = git(&repo, &["rev-parse", "restore-me"]).trim().to_string();
        git(
            &repo,
            &["update-ref", "refs/remotes/origin/restore-me", &restore_sha],
        );
        assert_eq!(
            resolve_committed_head_restore_ref(cwd, Some("restore-me"), None)
                .unwrap()
                .as_deref(),
            Some("origin/restore-me")
        );
        git(&bare, &["update-ref", "-d", "refs/heads/restore-me"]);
        let error = resolve_committed_head_restore_ref(cwd, Some("restore-me"), None).unwrap_err();
        assert!(
            error.0.contains("couldn't find remote ref refs/heads/restore-me"),
            "{}",
            error.0
        );
        assert!(!error.0.starts_with("git fetch failed:"), "{}", error.0);

        let _ = std::fs::remove_dir_all(&repo);
        let _ = std::fs::remove_dir_all(&bare);
    }

    #[test]
    fn create_branch_handler_publish_uses_mutation_capture_and_keeps_errors() {
        let repo = init_repo("create-branch");
        let bare = init_bare("create-branch-remote");
        let cwd = repo.to_str().unwrap();
        git(&repo, &["remote", "add", "origin", bare.to_str().unwrap()]);

        let result = crate::git_domain::handle(
            "git.createBranch",
            &json!({"cwd": cwd, "branch": "domain-feature", "publish": true}),
        )
        .unwrap();
        assert!(result.is_none());
        assert_eq!(
            git(&repo, &["branch", "--show-current"]).trim(),
            "domain-feature"
        );
        git(&bare, &["rev-parse", "--verify", "refs/heads/domain-feature"]);

        let error = crate::git_domain::handle(
            "git.createBranch",
            &json!({"cwd": cwd, "branch": "domain-feature"}),
        )
        .unwrap_err();
        assert!(
            error.0.starts_with("git checkout -b failed: "),
            "{}",
            error.0
        );
        assert!(error.0.contains("already exists"), "{}", error.0);

        git(&repo, &["remote", "remove", "origin"]);
        let error = crate::git_domain::handle(
            "git.createBranch",
            &json!({"cwd": cwd, "branch": "publish-without-origin", "publish": true}),
        )
        .unwrap_err();
        assert!(error.0.starts_with("git push failed: "), "{}", error.0);

        let _ = std::fs::remove_dir_all(&repo);
        let _ = std::fs::remove_dir_all(&bare);
    }

    #[test]
    fn stacked_action_feature_push_uses_branch_and_push_mutation_capture() {
        let repo = init_repo("stacked");
        let bare = init_bare("stacked-remote");
        let cwd = repo.to_str().unwrap();
        git(&repo, &["remote", "add", "origin", bare.to_str().unwrap()]);
        git(&repo, &["push", "-q", "-u", "origin", "main"]);

        let result = run_stacked_action(
            cwd,
            &json!({"cwd": cwd, "action": "push", "featureBranch": true}),
        )
        .unwrap();
        assert_eq!(result["action"], "push");
        assert_eq!(result["branch"]["status"], "created");
        let branch_name = result["branch"]["name"].as_str().unwrap();
        assert!(!branch_name.is_empty());
        assert_eq!(result["push"]["status"], "pushed");
        assert_eq!(result["push"]["setUpstream"], true);
        git(&bare, &["rev-parse", "--verify", &format!("refs/heads/{branch_name}")]);
        assert_eq!(
            git(&repo, &["branch", "--show-current"]).trim(),
            branch_name
        );

        let _ = std::fs::remove_dir_all(&repo);
        let _ = std::fs::remove_dir_all(&bare);
    }
}

#[cfg(test)]
mod checkout_stash_mutation_tests {
    use super::*;

    fn temp_path(tag: &str) -> PathBuf {
        let unique = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_nanos())
            .unwrap_or(0);
        let dir = std::env::temp_dir().join(format!(
            "synara-csm-pr-{tag}-{}-{unique}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    fn git(dir: &Path, args: &[&str]) -> String {
        let output = Command::new("git")
            .arg("-C")
            .arg(dir)
            .args(args)
            .output()
            .unwrap();
        assert!(
            output.status.success(),
            "git {:?}: {}",
            args,
            String::from_utf8_lossy(&output.stderr)
        );
        String::from_utf8_lossy(&output.stdout).to_string()
    }

    fn init_repo(tag: &str) -> PathBuf {
        let dir = temp_path(tag);
        git(&dir, &["init", "-q", "-b", "main"]);
        git(&dir, &["config", "user.name", "Handoff Stash Test"]);
        git(&dir, &["config", "user.email", "csm-pr@example.test"]);
        std::fs::write(dir.join("a.txt"), "one\n").unwrap();
        git(&dir, &["add", "-A"]);
        git(&dir, &["commit", "-q", "-m", "seed"]);
        dir
    }

    #[test]
    fn handoff_stash_helpers_use_mutation_capture_and_preserve_semantics() {
        let repo = init_repo("handoff-stash");
        let cwd = repo.to_str().unwrap();

        let clean = stash_working_tree(cwd, "no changes").unwrap();
        assert!(!clean.had_changes);
        assert!(clean.stash_ref.is_none());

        std::fs::write(repo.join("work.txt"), "work\n").unwrap();
        std::fs::write(repo.join("a.txt"), "changed\n").unwrap();
        let entry = stash_working_tree(cwd, "synara handoff test").unwrap();
        assert!(entry.had_changes);
        let sha = entry.stash_ref.expect("stash ref");
        let list = stdout(cwd, &["stash", "list"], "git").unwrap();
        assert!(list.contains("synara handoff test"), "{list}");
        assert!(!repo.join("work.txt").exists());

        git(&repo, &["branch", "feature"]);
        checkout_branch(cwd, "feature").unwrap();
        assert_eq!(
            stdout(cwd, &["branch", "--show-current"], "git")
                .unwrap()
                .trim(),
            "feature"
        );
        let error = checkout_branch(cwd, "missing-branch").unwrap_err();
        assert!(
            error
                .0
                .starts_with("Git command failed in GitCore.checkoutBranch.checkout: "),
            "{}",
            error.0
        );
        assert!(error.0.contains("missing-branch"), "{}", error.0);

        let head = read_head_ref(cwd).unwrap();
        checkout_detached(cwd, &head).unwrap();
        assert_eq!(
            stdout(cwd, &["rev-parse", "--abbrev-ref", "HEAD"], "git")
                .unwrap()
                .trim(),
            "HEAD"
        );
        let error = checkout_detached(cwd, "not-a-real-ref").unwrap_err();
        assert!(error.0.starts_with("git checkout failed: "), "{}", error.0);

        checkout_branch(cwd, "main").unwrap();
        let popped = pop_stash(cwd, Some(&sha));
        assert!(!popped.conflicts);
        assert_eq!(
            std::fs::read_to_string(repo.join("work.txt"))
                .unwrap()
                .trim(),
            "work"
        );
        assert!(stdout(cwd, &["stash", "list"], "git")
            .unwrap()
            .trim()
            .is_empty());

        std::fs::write(repo.join("a.txt"), "stash change\n").unwrap();
        let second = stash_working_tree(cwd, "second").unwrap();
        let second_sha = second.stash_ref.expect("second stash ref");
        std::fs::write(repo.join("a.txt"), "working change\n").unwrap();
        git(&repo, &["add", "a.txt"]);
        git(&repo, &["commit", "-q", "-m", "diverge"]);
        let conflicted = pop_stash(cwd, Some(&second_sha));
        assert!(conflicted.conflicts);
        let message = conflicted.message.unwrap_or_default();
        assert!(!message.is_empty(), "conflict message is preserved");
        assert!(
            !stdout(cwd, &["stash", "list"], "git")
                .unwrap()
                .trim()
                .is_empty(),
            "conflicted apply keeps the stash"
        );

        let _ = std::fs::remove_dir_all(&repo);
    }

    #[test]
    fn checkout_resolution_parsers_match_upstream() {
        assert_eq!(
            parse_tracking_branch_by_upstream_ref(
                "feature\torigin/feature\nother\torigin/other\n",
                "origin/feature"
            ),
            Some("feature".to_string())
        );
        assert_eq!(
            parse_tracking_branch_by_upstream_ref("feature\t\n", "origin/feature"),
            None
        );
        assert_eq!(
            derive_local_branch_name_from_remote_ref("origin/feature"),
            Some("feature".to_string())
        );
        assert_eq!(
            derive_local_branch_name_from_remote_ref("origin/feature/topic"),
            Some("feature/topic".to_string())
        );
        assert_eq!(derive_local_branch_name_from_remote_ref("feature"), None);
        assert_eq!(derive_local_branch_name_from_remote_ref("origin/"), None);

        let dirty = "error: Your local changes to the following files would be overwritten by checkout:\n\ta.txt\n\tb.txt\nPlease commit your changes or stash them before you switch branches.\nAborting";
        assert_eq!(
            parse_dirty_worktree_files(dirty),
            Some(vec!["a.txt".to_string(), "b.txt".to_string()])
        );
        let untracked = "error: The following untracked working tree files would be overwritten by merge:\n\tnew.txt\nPlease move or remove them before you merge.\nAborting";
        assert_eq!(
            parse_dirty_worktree_files(untracked),
            Some(vec!["new.txt".to_string()])
        );
        assert_eq!(
            parse_dirty_worktree_files("fatal: invalid reference: missing"),
            None
        );
    }
}
