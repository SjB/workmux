//! Forge abstraction layer — dispatches PR/check API calls to the right backend
//! (GitHub via `gh` CLI, Gitea via REST API) based on remote URL detection.

mod gitea;

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::{Mutex, OnceLock};

use anyhow::Result;
use tracing::debug;

use crate::github::{BranchSummary, PrDetails, PrSummary};

/// Supported forge backends.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ForgeKind {
    GitHub,
    Gitea,
}

static FORGE_CACHE: OnceLock<Mutex<HashMap<PathBuf, ForgeKind>>> = OnceLock::new();

/// Detect the forge backend for a repository by inspecting the origin remote URL.
/// Results are cached per repo root to avoid repeated network probes.
pub fn detect_forge(repo_root: &Path) -> ForgeKind {
    let cache_key = repo_root.to_path_buf();
    let cache = FORGE_CACHE.get_or_init(|| Mutex::new(HashMap::new()));
    if let Ok(cache) = cache.lock()
        && let Some(kind) = cache.get(&cache_key)
    {
        return *kind;
    }

    let kind = detect_forge_uncached(repo_root);

    if let Ok(mut cache) = cache.lock() {
        cache.insert(cache_key, kind);
    }
    kind
}

fn detect_forge_uncached(repo_root: &Path) -> ForgeKind {
    let url = match crate::git::get_remote_url_in("origin", Some(repo_root)) {
        Ok(url) => url,
        Err(e) => {
            debug!(error = %e, "forge:failed to get origin URL, defaulting to GitHub");
            return ForgeKind::GitHub;
        }
    };
    detect_forge_from_url(&url)
}

/// Detect the forge from a git remote URL string.
pub fn detect_forge_from_url(url: &str) -> ForgeKind {
    let host = extract_host(url);
    let host = host.as_deref().unwrap_or("");

    if host.is_empty() {
        return ForgeKind::GitHub;
    }

    // github.com is always GitHub
    if host.eq_ignore_ascii_case("github.com") {
        return ForgeKind::GitHub;
    }

    // Known Gitea patterns in hostname
    if host.contains("gitea") {
        return ForgeKind::Gitea;
    }

    // Probe the server: Gitea exposes /api/v1/version
    // Use a short timeout to avoid blocking
    if probe_gitea(host) {
        return ForgeKind::Gitea;
    }

    // Default to GitHub for unknown hosts (GitHub Enterprise, etc.)
    ForgeKind::GitHub
}

/// Extract the hostname from a git remote URL.
fn extract_host(url: &str) -> Option<String> {
    // HTTPS/HTTP: https://host/...
    if let Some(rest) = url
        .strip_prefix("https://")
        .or_else(|| url.strip_prefix("http://"))
    {
        return rest.split('/').next().map(|s| s.to_string());
    }

    // SSH shorthand: git@host:owner/repo
    if let Some(rest) = url.strip_prefix("git@") {
        return rest.split(':').next().map(|s| s.to_string());
    }

    // SSH URL: ssh://[user@]host/path
    if let Some(rest) = url.strip_prefix("ssh://") {
        let rest = rest.split('@').nth(1).unwrap_or(rest);
        return rest.split('/').next().map(|s| s.to_string());
    }

    None
}

/// Probe a host to see if it's running Gitea by checking /api/v1/version.
fn probe_gitea(host: &str) -> bool {
    let url = format!("https://{}/api/v1/version", host);
    match std::process::Command::new("curl")
        .args(["-sf", "--connect-timeout", "2", "--max-time", "3", &url])
        .output()
    {
        Ok(output) if output.status.success() => {
            // Gitea returns {"version":"..."} — check for it
            String::from_utf8(output.stdout)
                .map(|body| body.contains("\"version\""))
                .unwrap_or(false)
        }
        _ => {
            // Try HTTP fallback
            let url = format!("http://{}/api/v1/version", host);
            match std::process::Command::new("curl")
                .args(["-sf", "--connect-timeout", "2", "--max-time", "3", &url])
                .output()
            {
                Ok(output) if output.status.success() => {
                    String::from_utf8(output.stdout)
                        .map(|body| body.contains("\"version\""))
                        .unwrap_or(false)
                }
                _ => false,
            }
        }
    }
}

/// Fetch PR details for a specific PR number, auto-detecting the forge.
pub fn get_pr_details(repo_root: &Path, pr_number: u32) -> Result<PrDetails> {
    match detect_forge(repo_root) {
        ForgeKind::GitHub => crate::github::get_pr_details_in(Some(repo_root), pr_number),
        ForgeKind::Gitea => gitea::get_pr_details(repo_root, pr_number),
    }
}

/// Fetch all PRs for the current repository, auto-detecting the forge.
pub fn list_prs(repo_root: &Path) -> Result<HashMap<String, PrSummary>> {
    match detect_forge(repo_root) {
        ForgeKind::GitHub => crate::github::list_prs(),
        ForgeKind::Gitea => gitea::list_prs(repo_root),
    }
}

/// Fetch branch summaries (PR + check status) for specific branches.
pub fn list_branch_summaries(
    repo_root: &Path,
    branches: &[String],
) -> Result<HashMap<String, BranchSummary>> {
    match detect_forge(repo_root) {
        ForgeKind::GitHub => crate::github::list_branch_summaries(repo_root, branches),
        ForgeKind::Gitea => gitea::list_branch_summaries(repo_root, branches),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn detect_github_com_https() {
        assert_eq!(
            detect_forge_from_url("https://github.com/owner/repo.git"),
            ForgeKind::GitHub
        );
    }

    #[test]
    fn detect_github_com_ssh() {
        assert_eq!(
            detect_forge_from_url("git@github.com:owner/repo.git"),
            ForgeKind::GitHub
        );
    }

    #[test]
    fn detect_gitea_in_hostname_https() {
        assert_eq!(
            detect_forge_from_url("https://gitea.example.com/owner/repo.git"),
            ForgeKind::Gitea
        );
    }

    #[test]
    fn detect_gitea_in_hostname_ssh() {
        assert_eq!(
            detect_forge_from_url("git@gitea.example.com:owner/repo.git"),
            ForgeKind::Gitea
        );
    }

    #[test]
    fn detect_gitea_subdomain() {
        assert_eq!(
            detect_forge_from_url("https://git.gitea.io/owner/repo.git"),
            ForgeKind::Gitea
        );
    }

    #[test]
    fn detect_unknown_host_defaults_to_github() {
        // Unknown hosts without probe default to GitHub (for GHES compat)
        assert_eq!(
            detect_forge_from_url("https://github.enterprise.com/owner/repo.git"),
            ForgeKind::GitHub
        );
    }

    #[test]
    fn detect_empty_url_defaults_to_github() {
        assert_eq!(detect_forge_from_url(""), ForgeKind::GitHub);
    }

    #[test]
    fn detect_invalid_url_defaults_to_github() {
        assert_eq!(detect_forge_from_url("not-a-url"), ForgeKind::GitHub);
    }

    #[test]
    fn extract_host_https() {
        assert_eq!(
            extract_host("https://github.com/owner/repo.git"),
            Some("github.com".to_string())
        );
    }

    #[test]
    fn extract_host_ssh_shorthand() {
        assert_eq!(
            extract_host("git@github.com:owner/repo.git"),
            Some("github.com".to_string())
        );
    }

    #[test]
    fn extract_host_ssh_url() {
        assert_eq!(
            extract_host("ssh://git@github.com/owner/repo.git"),
            Some("github.com".to_string())
        );
    }

    #[test]
    fn extract_host_http() {
        assert_eq!(
            extract_host("http://gitea.local:3000/owner/repo.git"),
            Some("gitea.local:3000".to_string())
        );
    }

    #[test]
    fn extract_host_gitea_ssh() {
        assert_eq!(
            extract_host("git@gitea.example.com:owner/repo.git"),
            Some("gitea.example.com".to_string())
        );
    }
}
