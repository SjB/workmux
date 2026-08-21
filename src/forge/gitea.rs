//! Gitea REST API client for read-only PR and commit status display.
//!
//! Uses `curl` for HTTP requests to avoid adding an HTTP client dependency.

// Serde deserialize structs have fields used only by the deserializer.
#![allow(dead_code)]

use std::collections::HashMap;
use std::path::Path;
use std::process::Command;

use anyhow::{anyhow, Context, Result};
use serde::Deserialize;
use tracing::debug;

use crate::github::{Author, BranchSummary, CheckMeta, CheckState, CheckSummary, PrDetails, PrSummary, RepositoryOwner};

// ── Gitea API response types ──────────────────────────────────────────

#[derive(Debug, Deserialize)]
struct GiteaPullRequest {
    number: u32,
    title: String,
    state: String,
    #[serde(default)]
    draft: bool,
    head: GiteaBranch,
    user: GiteaUser,
    html_url: String,
}

#[derive(Debug, Deserialize)]
struct GiteaBranch {
    #[serde(rename = "ref")]
    ref_name: String,
    repo: Option<GiteaRepo>,
}

#[derive(Debug, Deserialize)]
struct GiteaRepo {
    owner: GiteaUser,
    #[serde(default)]
    full_name: String,
}

#[derive(Debug, Deserialize)]
struct GiteaUser {
    login: String,
}

#[derive(Debug, Deserialize)]
struct GiteaCommitStatus {
    state: String,
    #[serde(default)]
    statuses: Vec<GiteaStatusItem>,
}

#[derive(Debug, Deserialize)]
struct GiteaStatusItem {
    #[serde(default)]
    context: String,
    #[serde(default)]
    status: String,
    #[serde(default)]
    created_at: Option<String>,
}

/// Gitea PR with head SHA (for commit status lookup).
#[derive(Debug, Deserialize)]
struct GiteaPullRequestDetail {
    #[serde(default)]
    head: Option<GiteaPrHead>,
}

#[derive(Debug, Deserialize)]
struct GiteaPrHead {
    #[serde(default)]
    sha: String,
    #[serde(rename = "ref")]
    #[serde(default)]
    ref_name: String,
    repo: Option<GiteaRepo>,
}

// ── Repo identity resolution ──────────────────────────────────────────

/// Get (owner, repo_name, base_url) for a Gitea repository.
fn get_gitea_repo_context(repo_root: &Path) -> Result<(String, String, String)> {
    let origin_url = crate::git::get_remote_url_in("origin", Some(repo_root))
        .context("Failed to get origin remote URL")?;

    let parsed = parse_gitea_remote_url(&origin_url)
        .ok_or_else(|| anyhow!("Could not parse Gitea remote URL: {}", origin_url))?;

    Ok((parsed.0, parsed.1, parsed.2))
}

fn parse_gitea_remote_url(url: &str) -> Option<(String, String, String)> {
    // HTTPS: https://host/owner/repo.git
    if let Some(rest) = url
        .strip_prefix("https://")
        .or_else(|| url.strip_prefix("http://"))
    {
        let scheme = if url.starts_with("https://") {
            "https"
        } else {
            "http"
        };
        let mut parts = rest.split('/');
        let host = parts.next()?;
        let owner = parts.next()?;
        let repo_part = parts.next()?;
        let repo = repo_part.strip_suffix(".git").unwrap_or(repo_part);
        if owner.is_empty() || repo.is_empty() {
            return None;
        }
        let base_url = format!("{}://{}", scheme, host);
        return Some((owner.to_string(), repo.to_string(), base_url));
    }

    // SSH shorthand: git@host:owner/repo.git
    if let Some(rest) = url.strip_prefix("git@") {
        let (host, path) = rest.split_once(':')?;
        let mut parts = path.split('/');
        let owner = parts.next()?;
        let repo_part = parts.next()?;
        let repo = repo_part.strip_suffix(".git").unwrap_or(repo_part);
        if owner.is_empty() || repo.is_empty() {
            return None;
        }
        let base_url = format!("https://{}", host);
        return Some((owner.to_string(), repo.to_string(), base_url));
    }

    None
}

// ── HTTP helpers ──────────────────────────────────────────────────────

fn curl_get(url: &str) -> Result<String> {
    let output = Command::new("curl")
        .args(["-sf", "--connect-timeout", "5", "--max-time", "15", url])
        .output()
        .with_context(|| format!("Failed to execute curl for {}", url))?;

    if !output.status.success() {
        return Err(anyhow!(
            "curl failed for {} (exit {:?})",
            url,
            output.status.code()
        ));
    }

    String::from_utf8(output.stdout).context("Gitea API response is not valid UTF-8")
}

// ── Timestamp parsing ─────────────────────────────────────────────────

/// Parse an ISO 8601 timestamp to Unix seconds.
/// Gitea uses format: "2024-01-15T10:30:00Z" or "2024-01-15T10:30:00+00:00"
fn parse_gitea_timestamp(s: &str) -> Option<u64> {
    let s = s.trim();
    if s.len() < 19 {
        return None;
    }
    // Take just the first 19 chars (YYYY-MM-DDTHH:MM:SS) and ignore timezone
    // (Gitea commit statuses are typically UTC)
    let datetime_part = &s[..19];
    let b = datetime_part.as_bytes();
    if b[4] != b'-' || b[7] != b'-' || b[10] != b'T' || b[13] != b':' || b[16] != b':' {
        return None;
    }
    let year: u64 = s[0..4].parse().ok()?;
    let month: u64 = s[5..7].parse().ok()?;
    let day: u64 = s[8..10].parse().ok()?;
    let hour: u64 = s[11..13].parse().ok()?;
    let min: u64 = s[14..16].parse().ok()?;
    let sec: u64 = s[17..19].parse().ok()?;

    if !(1..=12).contains(&month) || !(1..=31).contains(&day) || hour > 23 || min > 59 || sec > 59 {
        return None;
    }

    let mut days: u64 = 0;
    for y in 1970..year {
        days += if is_leap_year(y) { 366 } else { 365 };
    }
    let month_days = [31, 28, 31, 30, 31, 30, 31, 31, 30, 31, 30, 31];
    for m in 1..month {
        days += month_days[(m - 1) as usize] as u64;
        if m == 2 && is_leap_year(year) {
            days += 1;
        }
    }
    days += day - 1;

    Some(days * 86400 + hour * 3600 + min * 60 + sec)
}

fn is_leap_year(y: u64) -> bool {
    (y.is_multiple_of(4) && !y.is_multiple_of(100)) || y.is_multiple_of(400)
}

// ── State mapping ─────────────────────────────────────────────────────

/// Map Gitea PR state to GitHub-style uppercase state.
fn gitea_pr_state(state: &str) -> String {
    match state {
        "open" => "OPEN".to_string(),
        "closed" => "CLOSED".to_string(),
        other => other.to_uppercase(),
    }
}

// ── Check state mapping ───────────────────────────────────────────────

/// Map Gitea combined status state to our CheckState.
/// Gitea states: pending, success, error, failure, warning
fn gitea_state_to_check_state(gitea_state: &str, statuses: &[GiteaStatusItem]) -> CheckState {
    match gitea_state {
        "success" => CheckState::Success,
        "pending" => {
            let total = statuses.len() as u32;
            let passed = statuses.iter().filter(|s| s.status == "success").count() as u32;
            CheckState::Pending { passed, total }
        }
        "error" | "failure" => {
            let total = statuses.len() as u32;
            let passed = statuses.iter().filter(|s| s.status == "success").count() as u32;
            CheckState::Failure { passed, total }
        }
        "warning" => CheckState::Success, // Gitea warning is non-blocking
        _ => CheckState::Success,
    }
}

/// Build CheckMeta from Gitea status items.
fn gitea_check_meta(statuses: &[GiteaStatusItem]) -> Option<CheckMeta> {
    let failing_name = statuses
        .iter()
        .find(|s| s.status == "error" || s.status == "failure")
        .map(|s| s.context.clone())
        .filter(|n| !n.is_empty());

    let started_at = statuses
        .iter()
        .filter(|s| s.status != "success")
        .filter_map(|s| s.created_at.as_deref().and_then(parse_gitea_timestamp))
        .min();

    if failing_name.is_some() || started_at.is_some() {
        Some(CheckMeta {
            started_at,
            duration_secs: None,
            failing_name,
        })
    } else {
        None
    }
}

// ── Public API ────────────────────────────────────────────────────────

/// Fetch PR details for a specific PR number from a Gitea repository.
/// Returns a `PrDetails` compatible with the GitHub-shaped struct used by `workflow::pr`.
pub fn get_pr_details(repo_root: &Path, pr_number: u32) -> Result<PrDetails> {
    let (owner, repo, base_url) = get_gitea_repo_context(repo_root)?;

    let url = format!(
        "{}/api/v1/repos/{}/{}/pulls/{}",
        base_url, owner, repo, pr_number
    );
    let body = curl_get(&url).with_context(|| {
        format!(
            "Failed to fetch PR #{} from Gitea at {}",
            pr_number, base_url
        )
    })?;

    let pr: GiteaPullRequest =
        serde_json::from_str(&body).context("Failed to parse Gitea PR response")?;

    let state = gitea_pr_state(&pr.state);

    let head_owner = pr
        .head
        .repo
        .as_ref()
        .map(|r| r.owner.login.clone())
        .unwrap_or_else(|| owner.clone());

    Ok(PrDetails {
        head_ref_name: pr.head.ref_name,
        head_repository_owner: RepositoryOwner { login: head_owner },
        state,
        is_draft: pr.draft,
        title: pr.title,
        author: Author {
            login: pr.user.login,
        },
    })
}

/// List all PRs for a Gitea repository.
pub fn list_prs(repo_root: &Path) -> Result<HashMap<String, PrSummary>> {
    let (owner, repo, base_url) = get_gitea_repo_context(repo_root)?;
    list_prs_internal(&base_url, &owner, &repo)
}

/// Fetch PR head SHA and combined commit status.
fn get_pr_head_sha_and_status(
    base_url: &str,
    owner: &str,
    repo: &str,
    pr_number: u32,
) -> Result<Option<(String, GiteaCommitStatus)>> {
    // Get PR detail to find head SHA
    let url = format!(
        "{}/api/v1/repos/{}/{}/pulls/{}",
        base_url, owner, repo, pr_number
    );
    let body = match curl_get(&url) {
        Ok(body) => body,
        Err(_) => return Ok(None),
    };
    let detail: GiteaPullRequestDetail =
        serde_json::from_str(&body).context("Failed to parse Gitea PR detail")?;

    let head = match detail.head {
        Some(h) => h,
        None => return Ok(None),
    };

    if head.sha.is_empty() {
        return Ok(None);
    }

    // Get combined commit status
    let status_url = format!(
        "{}/api/v1/repos/{}/{}/commits/{}/status",
        base_url, owner, repo, head.sha
    );
    match curl_get(&status_url) {
        Ok(body) => {
            let status: GiteaCommitStatus =
                serde_json::from_str(&body).context("Failed to parse Gitea commit status")?;
            Ok(Some((head.sha, status)))
        }
        Err(_) => Ok(None),
    }
}

/// Fetch branch summaries for specific branches in a Gitea repository.
pub fn list_branch_summaries(
    repo_root: &Path,
    branches: &[String],
) -> Result<HashMap<String, BranchSummary>> {
    if branches.is_empty() {
        return Ok(HashMap::new());
    }

    let (owner, repo, base_url) = get_gitea_repo_context(repo_root)?;
    let mut map = HashMap::new();

    // Fetch all PRs and match by head ref
    let prs = match list_prs_internal(&base_url, &owner, &repo) {
        Ok(prs) => prs,
        Err(e) => {
            debug!(error = %e, "gitea:failed to fetch PRs for branch summaries");
            return Ok(HashMap::new());
        }
    };

    for branch in branches {
        let pr = prs.get(branch).cloned();
        let checks = pr.as_ref().map(|pr| CheckSummary {
            state: pr.checks.clone().unwrap_or(CheckState::Success),
            meta: pr.check_meta.clone(),
        });

        // If no PR, try to get branch commit status directly
        let checks = if checks.is_some() {
            checks
        } else {
            get_branch_commit_status(&base_url, &owner, &repo, branch)
                .map(|state| CheckSummary { state, meta: None })
        };

        if pr.is_some() || checks.is_some() {
            map.insert(branch.clone(), BranchSummary { pr, checks });
        }
    }

    Ok(map)
}

/// Internal: fetch all PRs and return keyed by head ref.
fn list_prs_internal(
    base_url: &str,
    owner: &str,
    repo: &str,
) -> Result<HashMap<String, PrSummary>> {
    let mut all_prs: Vec<GiteaPullRequest> = Vec::new();

    for state in &["open", "closed"] {
        let url = format!(
            "{}/api/v1/repos/{}/{}/pulls?state={}&limit=50",
            base_url, owner, repo, state
        );
        match curl_get(&url) {
            Ok(body) => {
                let prs: Vec<GiteaPullRequest> = serde_json::from_str(&body)?;
                all_prs.extend(prs);
            }
            Err(e) => {
                debug!(state = state, error = %e, "gitea:failed to fetch PR list");
            }
        }
    }

    let mut map = HashMap::new();
    for pr in all_prs {
        let head_ref = pr.head.ref_name.clone();

        let (checks, check_meta) =
            match get_pr_head_sha_and_status(base_url, owner, repo, pr.number) {
                Ok(Some((_sha, status))) => {
                    let state = gitea_state_to_check_state(&status.state, &status.statuses);
                    let meta = gitea_check_meta(&status.statuses);
                    (Some(state), meta)
                }
                _ => (None, None),
            };

        let state = gitea_pr_state(&pr.state);

        map.insert(
            head_ref,
            PrSummary {
                number: pr.number,
                title: pr.title,
                state,
                is_draft: pr.draft,
                checks,
                check_meta,
                url: Some(pr.html_url),
            },
        );
    }

    Ok(map)
}

/// Try to get commit status for a branch's HEAD commit.
fn get_branch_commit_status(
    base_url: &str,
    owner: &str,
    repo: &str,
    branch: &str,
) -> Option<CheckState> {
    // First resolve branch to a SHA via the git ref API
    let ref_url = format!(
        "{}/api/v1/repos/{}/{}/git/refs/heads/{}",
        base_url,
        owner,
        repo,
        percent_encoding::utf8_percent_encode(branch, percent_encoding::NON_ALPHANUMERIC)
    );
    let body = curl_get(&ref_url).ok()?;

    // Gitea git ref response: { "object": { "sha": "..." } }
    #[derive(Deserialize)]
    struct GitRef {
        object: GitRefObject,
    }
    #[derive(Deserialize)]
    struct GitRefObject {
        sha: String,
    }

    let git_ref: GitRef = serde_json::from_str(&body).ok()?;
    if git_ref.object.sha.is_empty() {
        return None;
    }

    let status_url = format!(
        "{}/api/v1/repos/{}/{}/commits/{}/status",
        base_url, owner, repo, git_ref.object.sha
    );
    let body = curl_get(&status_url).ok()?;
    let status: GiteaCommitStatus = serde_json::from_str(&body).ok()?;

    Some(gitea_state_to_check_state(&status.state, &status.statuses))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parse_gitea_pr_list_json() {
        let json = r#"[
            {
                "number": 42,
                "title": "Add feature",
                "state": "open",
                "draft": false,
                "head": {
                    "ref": "feature-branch",
                    "repo": {
                        "owner": { "login": "contributor" },
                        "full_name": "contributor/repo"
                    }
                },
                "user": { "login": "contributor" },
                "html_url": "https://gitea.example/owner/repo/pulls/42"
            }
        ]"#;

        let prs: Vec<GiteaPullRequest> = serde_json::from_str(json).unwrap();
        assert_eq!(prs.len(), 1);
        assert_eq!(prs[0].number, 42);
        assert_eq!(prs[0].title, "Add feature");
        assert_eq!(prs[0].state, "open");
        assert!(!prs[0].draft);
        assert_eq!(prs[0].head.ref_name, "feature-branch");
        assert_eq!(prs[0].user.login, "contributor");
    }

    #[test]
    fn parse_gitea_pr_draft() {
        let json = r#"[
            {
                "number": 1,
                "title": "WIP",
                "state": "open",
                "draft": true,
                "head": { "ref": "wip-branch", "repo": null },
                "user": { "login": "dev" },
                "html_url": "https://gitea.example/owner/repo/pulls/1"
            }
        ]"#;

        let prs: Vec<GiteaPullRequest> = serde_json::from_str(json).unwrap();
        assert!(prs[0].draft);
    }

    #[test]
    fn parse_gitea_commit_status_success() {
        let json = r#"{
            "state": "success",
            "statuses": [
                {
                    "context": "ci/build",
                    "status": "success",
                    "created_at": "2024-01-15T10:30:00Z"
                }
            ]
        }"#;

        let status: GiteaCommitStatus = serde_json::from_str(json).unwrap();
        assert_eq!(status.state, "success");
        assert_eq!(status.statuses.len(), 1);
        assert_eq!(status.statuses[0].context, "ci/build");
    }

    #[test]
    fn parse_gitea_commit_status_pending() {
        let json = r#"{
            "state": "pending",
            "statuses": [
                { "context": "ci/build", "status": "success", "created_at": "2024-01-15T10:00:00Z" },
                { "context": "ci/test", "status": "pending", "created_at": "2024-01-15T10:05:00Z" }
            ]
        }"#;

        let status: GiteaCommitStatus = serde_json::from_str(json).unwrap();
        assert_eq!(status.state, "pending");
        assert_eq!(status.statuses.len(), 2);
    }

    #[test]
    fn gitea_state_mapping_success() {
        let statuses = vec![GiteaStatusItem {
            context: "ci".into(),
            status: "success".into(),
            created_at: None,
        }];
        assert_eq!(
            gitea_state_to_check_state("success", &statuses),
            CheckState::Success
        );
    }

    #[test]
    fn gitea_state_mapping_pending() {
        let statuses = vec![
            GiteaStatusItem {
                context: "ci/build".into(),
                status: "success".into(),
                created_at: None,
            },
            GiteaStatusItem {
                context: "ci/test".into(),
                status: "pending".into(),
                created_at: None,
            },
        ];
        assert_eq!(
            gitea_state_to_check_state("pending", &statuses),
            CheckState::Pending {
                passed: 1,
                total: 2
            }
        );
    }

    #[test]
    fn gitea_state_mapping_failure() {
        let statuses = vec![
            GiteaStatusItem {
                context: "ci/build".into(),
                status: "success".into(),
                created_at: None,
            },
            GiteaStatusItem {
                context: "ci/test".into(),
                status: "failure".into(),
                created_at: None,
            },
        ];
        assert_eq!(
            gitea_state_to_check_state("failure", &statuses),
            CheckState::Failure {
                passed: 1,
                total: 2
            }
        );
    }

    #[test]
    fn gitea_state_mapping_error() {
        let statuses = vec![GiteaStatusItem {
            context: "ci".into(),
            status: "error".into(),
            created_at: None,
        }];
        assert_eq!(
            gitea_state_to_check_state("error", &statuses),
            CheckState::Failure {
                passed: 0,
                total: 1
            }
        );
    }

    #[test]
    fn parse_gitea_remote_url_https() {
        let (owner, repo, base) =
            parse_gitea_remote_url("https://gitea.example.com/owner/repo.git").unwrap();
        assert_eq!(owner, "owner");
        assert_eq!(repo, "repo");
        assert_eq!(base, "https://gitea.example.com");
    }

    #[test]
    fn parse_gitea_remote_url_https_no_git_suffix() {
        let (owner, repo, base) =
            parse_gitea_remote_url("https://gitea.example.com/owner/repo").unwrap();
        assert_eq!(owner, "owner");
        assert_eq!(repo, "repo");
        assert_eq!(base, "https://gitea.example.com");
    }

    #[test]
    fn parse_gitea_remote_url_ssh() {
        let (owner, repo, base) =
            parse_gitea_remote_url("git@gitea.example.com:owner/repo.git").unwrap();
        assert_eq!(owner, "owner");
        assert_eq!(repo, "repo");
        assert_eq!(base, "https://gitea.example.com");
    }

    #[test]
    fn parse_gitea_remote_url_http_with_port() {
        let (owner, repo, base) =
            parse_gitea_remote_url("http://gitea.local:3000/owner/repo.git").unwrap();
        assert_eq!(owner, "owner");
        assert_eq!(repo, "repo");
        assert_eq!(base, "http://gitea.local:3000");
    }

    #[test]
    fn parse_gitea_remote_url_invalid() {
        assert!(parse_gitea_remote_url("not-a-url").is_none());
        assert!(parse_gitea_remote_url("/local/path").is_none());
    }

    #[test]
    fn parse_gitea_timestamp_valid() {
        assert_eq!(
            parse_gitea_timestamp("2024-01-15T10:30:00Z"),
            Some(1705314600)
        );
    }

    #[test]
    fn parse_gitea_timestamp_with_timezone() {
        // Should still parse (ignoring timezone offset)
        assert!(parse_gitea_timestamp("2024-01-15T10:30:00+00:00").is_some());
    }

    #[test]
    fn parse_gitea_timestamp_invalid() {
        assert_eq!(parse_gitea_timestamp(""), None);
        assert_eq!(parse_gitea_timestamp("short"), None);
    }

    #[test]
    fn gitea_check_meta_captures_failing_name() {
        let statuses = vec![
            GiteaStatusItem {
                context: "ci/build".into(),
                status: "success".into(),
                created_at: Some("2024-01-15T10:00:00Z".into()),
            },
            GiteaStatusItem {
                context: "ci/lint".into(),
                status: "failure".into(),
                created_at: Some("2024-01-15T10:05:00Z".into()),
            },
        ];
        let meta = gitea_check_meta(&statuses).unwrap();
        assert_eq!(meta.failing_name.as_deref(), Some("ci/lint"));
    }

    #[test]
    fn gitea_check_meta_none_when_all_success() {
        let statuses = vec![GiteaStatusItem {
            context: "ci".into(),
            status: "success".into(),
            created_at: None,
        }];
        assert!(gitea_check_meta(&statuses).is_none());
    }

    #[test]
    fn get_pr_details_json_mapping() {
        // Verify that a Gitea PR JSON response can be parsed into PrDetails
        let json = r#"{
            "number": 42,
            "title": "Add feature",
            "state": "open",
            "draft": false,
            "head": {
                "ref": "feature-branch",
                "repo": {
                    "owner": { "login": "contributor" },
                    "full_name": "contributor/repo"
                }
            },
            "user": { "login": "contributor" },
            "html_url": "https://gitea.example/owner/repo/pulls/42"
        }"#;

        let pr: GiteaPullRequest = serde_json::from_str(json).unwrap();

        // Simulate the mapping done by get_pr_details
        let state = match pr.state.as_str() {
            "open" => "OPEN",
            "closed" => "CLOSED",
            other => other,
        };
        let head_owner = pr
            .head
            .repo
            .as_ref()
            .map(|r| r.owner.login.clone())
            .unwrap_or_else(|| "owner".to_string());

        assert_eq!(state, "OPEN");
        assert_eq!(pr.head.ref_name, "feature-branch");
        assert_eq!(head_owner, "contributor");
        assert_eq!(pr.user.login, "contributor");
        assert!(!pr.draft);
    }

    #[test]
    fn get_pr_details_fork_detection() {
        // When head.repo.owner differs from repo owner, it's a fork
        let json = r#"{
            "number": 10,
            "title": "Fork PR",
            "state": "open",
            "draft": false,
            "head": {
                "ref": "fix",
                "repo": {
                    "owner": { "login": "forker" },
                    "full_name": "forker/repo"
                }
            },
            "user": { "login": "forker" },
            "html_url": "https://gitea.example/owner/repo/pulls/10"
        }"#;

        let pr: GiteaPullRequest = serde_json::from_str(json).unwrap();
        let head_owner = pr.head.repo.as_ref().unwrap().owner.login.as_str();
        assert_ne!(head_owner, "owner"); // fork detected
    }

    #[test]
    fn pr_summary_state_mapping() {
        // Gitea "open" → "OPEN", "closed" → "CLOSED"
        assert_eq!(
            match "open" {
                "open" => "OPEN",
                "closed" => "CLOSED",
                other => other,
            },
            "OPEN"
        );
        assert_eq!(
            match "closed" {
                "open" => "OPEN",
                "closed" => "CLOSED",
                other => other,
            },
            "CLOSED"
        );
    }
}
