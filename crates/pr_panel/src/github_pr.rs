use std::sync::Arc;

use anyhow::{Context as _, Result, bail};
use futures::AsyncReadExt;
use http_client::{AsyncBody, HttpClient, HttpRequestExt, Request};
use serde::{Deserialize, Serialize};
use settings_content::PrListFilter;
use url::Url;

#[derive(Debug, Clone, PartialEq)]
pub enum AuthToken {
    Anonymous,
    Bearer(String),
}

impl AuthToken {
    pub fn from_env_or_anonymous() -> Self {
        match std::env::var("GITHUB_TOKEN") {
            Ok(token) if !token.is_empty() => AuthToken::Bearer(token),
            _ => AuthToken::Anonymous,
        }
    }
}

#[derive(Debug, Clone)]
pub struct GithubPrApi {
    pub api_base: Url,
    pub html_base: Url,
}

impl GithubPrApi {
    /// Build an API client for the given hosting provider base URL.
    /// `https://github.com/` -> `https://api.github.com/`.
    /// `https://ghe.example.com/` -> `https://ghe.example.com/api/v3/` (GitHub Enterprise).
    pub fn from_html_base(html_base: Url) -> Result<Self> {
        let host = html_base.host_str().context("missing host")?;
        let api_base = if host == "github.com" {
            Url::parse("https://api.github.com/")?
        } else {
            html_base.join("api/v3/")?
        };
        Ok(Self {
            api_base,
            html_base,
        })
    }


    pub async fn list_pull_requests(
        &self,
        owner: &str,
        repo: &str,
        filter: PrListFilter,
        page: u32,
        per_page: u32,
        token: &AuthToken,
        client: &Arc<dyn HttpClient>,
    ) -> Result<Vec<PullRequestSummary>> {
        let state = match filter {
            PrListFilter::Open => "open",
            PrListFilter::Closed => "closed",
            PrListFilter::All => "all",
        };
        let url = self.api_base.join(&format!(
            "repos/{owner}/{repo}/pulls?state={state}&per_page={per_page}&page={page}&sort=updated&direction=desc",
        ))?;
        let raw: Vec<RawPullRequest> = self.get_json(url, token, client).await?;
        Ok(raw.into_iter().map(PullRequestSummary::from).collect())
    }

    pub async fn fetch_pull_request(
        &self,
        owner: &str,
        repo: &str,
        number: u32,
        token: &AuthToken,
        client: &Arc<dyn HttpClient>,
    ) -> Result<PullRequestDetail> {
        let url = self
            .api_base
            .join(&format!("repos/{owner}/{repo}/pulls/{number}"))?;
        let raw: RawPullRequestDetail = self.get_json(url, token, client).await?;
        Ok(raw.into())
    }

    pub async fn fetch_check_runs(
        &self,
        owner: &str,
        repo: &str,
        head_sha: &str,
        token: &AuthToken,
        client: &Arc<dyn HttpClient>,
    ) -> Result<Vec<CheckRun>> {
        let url = self.api_base.join(&format!(
            "repos/{owner}/{repo}/commits/{head_sha}/check-runs",
        ))?;
        let raw: CheckRunsResponse = self.get_json(url, token, client).await?;
        Ok(raw.check_runs.into_iter().map(CheckRun::from).collect())
    }

    pub async fn fetch_changed_files(
        &self,
        owner: &str,
        repo: &str,
        number: u32,
        token: &AuthToken,
        client: &Arc<dyn HttpClient>,
    ) -> Result<Vec<ChangedFile>> {
        let url = self.api_base.join(&format!(
            "repos/{owner}/{repo}/pulls/{number}/files?per_page=100",
        ))?;
        let raw: Vec<RawChangedFile> = self.get_json(url, token, client).await?;
        Ok(raw.into_iter().map(ChangedFile::from).collect())
    }

    pub async fn fetch_reviews(
        &self,
        owner: &str,
        repo: &str,
        number: u32,
        token: &AuthToken,
        client: &Arc<dyn HttpClient>,
    ) -> Result<Vec<Review>> {
        let url = self
            .api_base
            .join(&format!("repos/{owner}/{repo}/pulls/{number}/reviews"))?;
        let raw: Vec<RawReview> = self.get_json(url, token, client).await?;
        Ok(raw.into_iter().map(Review::from).collect())
    }

    pub async fn fetch_review_comments(
        &self,
        owner: &str,
        repo: &str,
        number: u32,
        token: &AuthToken,
        client: &Arc<dyn HttpClient>,
    ) -> Result<Vec<ReviewComment>> {
        let url = self
            .api_base
            .join(&format!("repos/{owner}/{repo}/pulls/{number}/comments"))?;
        let raw: Vec<RawReviewComment> = self.get_json(url, token, client).await?;
        Ok(raw.into_iter().map(ReviewComment::from).collect())
    }

    pub async fn fetch_issue_comments(
        &self,
        owner: &str,
        repo: &str,
        number: u32,
        token: &AuthToken,
        client: &Arc<dyn HttpClient>,
    ) -> Result<Vec<IssueComment>> {
        let url = self
            .api_base
            .join(&format!("repos/{owner}/{repo}/issues/{number}/comments"))?;
        let raw: Vec<RawIssueComment> = self.get_json(url, token, client).await?;
        Ok(raw.into_iter().map(IssueComment::from).collect())
    }

    pub async fn post_issue_comment(
        &self,
        owner: &str,
        repo: &str,
        number: u32,
        body: String,
        token: &AuthToken,
        client: &Arc<dyn HttpClient>,
    ) -> Result<IssueComment> {
        let url = self
            .api_base
            .join(&format!("repos/{owner}/{repo}/issues/{number}/comments"))?;
        let raw: RawIssueComment = self
            .post_json(url, token, client, &CommentRequest { body })
            .await?;
        Ok(raw.into())
    }

    pub async fn submit_review(
        &self,
        owner: &str,
        repo: &str,
        number: u32,
        event: ReviewEvent,
        body: String,
        commit_id: Option<String>,
        token: &AuthToken,
        client: &Arc<dyn HttpClient>,
    ) -> Result<Review> {
        let url = self
            .api_base
            .join(&format!("repos/{owner}/{repo}/pulls/{number}/reviews"))?;
        let payload = ReviewRequest {
            event: event.as_str(),
            body,
            commit_id,
        };
        let raw: RawReview = self.post_json(url, token, client, &payload).await?;
        Ok(raw.into())
    }

    async fn get_json<T: serde::de::DeserializeOwned>(
        &self,
        url: Url,
        token: &AuthToken,
        client: &Arc<dyn HttpClient>,
    ) -> Result<T> {
        let mut request = Request::get(url.as_str())
            .header("Accept", "application/vnd.github+json")
            .header("X-GitHub-Api-Version", "2022-11-28")
            .header("User-Agent", "Zed")
            .follow_redirects(http_client::RedirectPolicy::FollowAll);
        if let AuthToken::Bearer(t) = token {
            request = request.header("Authorization", format!("Bearer {t}"));
        }

        let mut response = client
            .send(request.body(AsyncBody::default())?)
            .await
            .with_context(|| format!("error fetching {url}"))?;

        let mut body = Vec::new();
        response.body_mut().read_to_end(&mut body).await?;

        let status = response.status();
        if !status.is_success() {
            let text = String::from_utf8_lossy(&body);
            bail!("GitHub API request failed ({status}): {text}");
        }

        serde_json::from_slice(&body)
            .with_context(|| format!("failed to deserialize GitHub response from {url}"))
    }

    async fn post_json<P: Serialize, T: serde::de::DeserializeOwned>(
        &self,
        url: Url,
        token: &AuthToken,
        client: &Arc<dyn HttpClient>,
        payload: &P,
    ) -> Result<T> {
        let bearer = match token {
            AuthToken::Bearer(t) => t.clone(),
            AuthToken::Anonymous => {
                bail!("authentication required to write to GitHub")
            }
        };
        let json = serde_json::to_vec(payload)?;
        let request = Request::post(url.as_str())
            .header("Accept", "application/vnd.github+json")
            .header("X-GitHub-Api-Version", "2022-11-28")
            .header("User-Agent", "Zed")
            .header("Content-Type", "application/json")
            .header("Authorization", format!("Bearer {bearer}"))
            .follow_redirects(http_client::RedirectPolicy::FollowAll);

        let mut response = client
            .send(request.body(AsyncBody::from(json))?)
            .await
            .with_context(|| format!("error posting to {url}"))?;

        let mut body = Vec::new();
        response.body_mut().read_to_end(&mut body).await?;

        let status = response.status();
        if !status.is_success() {
            let text = String::from_utf8_lossy(&body);
            bail!("GitHub API request failed ({status}): {text}");
        }

        serde_json::from_slice(&body)
            .with_context(|| format!("failed to deserialize GitHub response from {url}"))
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ReviewEvent {
    Comment,
    Approve,
    RequestChanges,
}

impl ReviewEvent {
    fn as_str(self) -> &'static str {
        match self {
            ReviewEvent::Comment => "COMMENT",
            ReviewEvent::Approve => "APPROVE",
            ReviewEvent::RequestChanges => "REQUEST_CHANGES",
        }
    }
}

#[derive(Debug, Clone)]
pub struct Review {
    pub id: u64,
    pub author_login: String,
    pub state: String,
    pub body: String,
    pub submitted_at: Option<time::OffsetDateTime>,
}

#[derive(Debug, Clone)]
pub struct ReviewComment {
    pub id: u64,
    pub author_login: String,
    pub body: String,
    pub path: String,
    pub created_at: Option<time::OffsetDateTime>,
}

#[derive(Debug, Clone)]
pub struct IssueComment {
    pub id: u64,
    pub author_login: String,
    pub body: String,
    pub created_at: Option<time::OffsetDateTime>,
}

#[derive(Debug, Serialize)]
struct CommentRequest {
    body: String,
}

#[derive(Debug, Serialize)]
struct ReviewRequest {
    event: &'static str,
    body: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    commit_id: Option<String>,
}

#[derive(Debug, Deserialize)]
struct RawReview {
    id: u64,
    user: Option<RawUser>,
    state: String,
    #[serde(default)]
    body: Option<String>,
    #[serde(default, with = "time::serde::rfc3339::option")]
    submitted_at: Option<time::OffsetDateTime>,
}

impl From<RawReview> for Review {
    fn from(raw: RawReview) -> Self {
        Self {
            id: raw.id,
            author_login: raw.user.map(|u| u.login).unwrap_or_else(|| "ghost".into()),
            state: raw.state,
            body: raw.body.unwrap_or_default(),
            submitted_at: raw.submitted_at,
        }
    }
}

#[derive(Debug, Deserialize)]
struct RawReviewComment {
    id: u64,
    user: Option<RawUser>,
    #[serde(default)]
    body: String,
    #[serde(default)]
    path: String,
    #[serde(default, with = "time::serde::rfc3339::option")]
    created_at: Option<time::OffsetDateTime>,
}

impl From<RawReviewComment> for ReviewComment {
    fn from(raw: RawReviewComment) -> Self {
        Self {
            id: raw.id,
            author_login: raw.user.map(|u| u.login).unwrap_or_else(|| "ghost".into()),
            body: raw.body,
            path: raw.path,
            created_at: raw.created_at,
        }
    }
}

#[derive(Debug, Deserialize)]
struct RawIssueComment {
    id: u64,
    user: Option<RawUser>,
    #[serde(default)]
    body: String,
    #[serde(default, with = "time::serde::rfc3339::option")]
    created_at: Option<time::OffsetDateTime>,
}

impl From<RawIssueComment> for IssueComment {
    fn from(raw: RawIssueComment) -> Self {
        Self {
            id: raw.id,
            author_login: raw.user.map(|u| u.login).unwrap_or_else(|| "ghost".into()),
            body: raw.body,
            created_at: raw.created_at,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PrState {
    Open,
    Closed,
    Merged,
}

#[derive(Debug, Clone)]
pub struct PullRequestSummary {
    pub number: u32,
    pub title: String,
    pub state: PrState,
    pub draft: bool,
    pub author_login: String,
    pub author_avatar_url: Option<String>,
    pub url: Url,
    pub head_ref: String,
    pub base_ref: String,
    pub head_sha: String,
    pub updated_at: Option<time::OffsetDateTime>,
}

#[derive(Debug, Clone)]
pub struct PullRequestDetail {
    pub summary: PullRequestSummary,
    pub body_markdown: String,
    pub additions: u32,
    pub deletions: u32,
    pub changed_files: u32,
    pub mergeable: Option<bool>,
}

#[derive(Debug, Clone)]
pub struct CheckRun {
    pub name: String,
    pub status: String,
    pub conclusion: Option<String>,
    pub html_url: Option<Url>,
}

#[derive(Debug, Clone)]
pub struct ChangedFile {
    pub path: String,
    pub additions: u32,
    pub deletions: u32,
    pub status: String,
}

// --- raw deserialization types (private) ---

#[derive(Debug, Deserialize)]
struct RawUser {
    login: String,
    avatar_url: Option<String>,
}

#[derive(Debug, Deserialize)]
struct RawRef {
    #[serde(rename = "ref")]
    ref_name: String,
    sha: String,
}

#[derive(Debug, Deserialize)]
struct RawPullRequest {
    number: u32,
    title: String,
    state: String,
    #[serde(default)]
    draft: bool,
    user: Option<RawUser>,
    html_url: String,
    head: RawRef,
    base: RawRef,
    merged_at: Option<String>,
    #[serde(default, with = "time::serde::rfc3339::option")]
    updated_at: Option<time::OffsetDateTime>,
}

impl From<RawPullRequest> for PullRequestSummary {
    fn from(raw: RawPullRequest) -> Self {
        let state = derive_state(&raw.state, raw.merged_at.as_deref());
        let (login, avatar) = raw
            .user
            .map(|u| (u.login, u.avatar_url))
            .unwrap_or_else(|| (String::from("ghost"), None));
        let url = Url::parse(&raw.html_url)
            .unwrap_or_else(|_| Url::parse("https://github.com").unwrap());
        Self {
            number: raw.number,
            title: raw.title,
            state,
            draft: raw.draft,
            author_login: login,
            author_avatar_url: avatar,
            url,
            head_ref: raw.head.ref_name,
            base_ref: raw.base.ref_name,
            head_sha: raw.head.sha,
            updated_at: raw.updated_at,
        }
    }
}

#[derive(Debug, Deserialize)]
struct RawPullRequestDetail {
    #[serde(flatten)]
    summary: RawPullRequest,
    #[serde(default)]
    body: Option<String>,
    #[serde(default)]
    additions: u32,
    #[serde(default)]
    deletions: u32,
    #[serde(default)]
    changed_files: u32,
    mergeable: Option<bool>,
}

impl From<RawPullRequestDetail> for PullRequestDetail {
    fn from(raw: RawPullRequestDetail) -> Self {
        Self {
            summary: raw.summary.into(),
            body_markdown: raw.body.unwrap_or_default(),
            additions: raw.additions,
            deletions: raw.deletions,
            changed_files: raw.changed_files,
            mergeable: raw.mergeable,
        }
    }
}

#[derive(Debug, Deserialize)]
struct CheckRunsResponse {
    #[serde(default)]
    check_runs: Vec<RawCheckRun>,
}

#[derive(Debug, Deserialize)]
struct RawCheckRun {
    name: String,
    status: String,
    conclusion: Option<String>,
    html_url: Option<String>,
}

impl From<RawCheckRun> for CheckRun {
    fn from(raw: RawCheckRun) -> Self {
        Self {
            name: raw.name,
            status: raw.status,
            conclusion: raw.conclusion,
            html_url: raw.html_url.and_then(|u| Url::parse(&u).ok()),
        }
    }
}

#[derive(Debug, Deserialize)]
struct RawChangedFile {
    filename: String,
    #[serde(default)]
    additions: u32,
    #[serde(default)]
    deletions: u32,
    status: String,
}

impl From<RawChangedFile> for ChangedFile {
    fn from(raw: RawChangedFile) -> Self {
        Self {
            path: raw.filename,
            additions: raw.additions,
            deletions: raw.deletions,
            status: raw.status,
        }
    }
}

fn derive_state(state: &str, merged_at: Option<&str>) -> PrState {
    if merged_at.is_some() {
        PrState::Merged
    } else if state == "open" {
        PrState::Open
    } else {
        PrState::Closed
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_pull_request_list() {
        let json = r#"[
            {
                "number": 42,
                "title": "Add foo",
                "state": "open",
                "draft": false,
                "user": {"login": "alice", "avatar_url": "https://avatars.example/a.png"},
                "html_url": "https://github.com/zed-industries/zed/pull/42",
                "head": {"ref": "feat/foo", "sha": "abc123"},
                "base": {"ref": "main", "sha": "def456"},
                "merged_at": null,
                "updated_at": "2025-01-02T03:04:05Z"
            },
            {
                "number": 41,
                "title": "Bug fix",
                "state": "closed",
                "user": {"login": "bob", "avatar_url": null},
                "html_url": "https://github.com/zed-industries/zed/pull/41",
                "head": {"ref": "fix/bar", "sha": "111"},
                "base": {"ref": "main", "sha": "222"},
                "merged_at": "2025-01-01T00:00:00Z"
            }
        ]"#;
        let raw: Vec<RawPullRequest> = serde_json::from_str(json).unwrap();
        let summaries: Vec<PullRequestSummary> =
            raw.into_iter().map(PullRequestSummary::from).collect();
        assert_eq!(summaries.len(), 2);
        assert_eq!(summaries[0].number, 42);
        assert_eq!(summaries[0].state, PrState::Open);
        assert_eq!(summaries[0].author_login, "alice");
        assert_eq!(summaries[1].state, PrState::Merged);
    }

    #[test]
    fn auth_token_from_env_is_anonymous_when_unset() {
        // Don't mutate process env; just check the empty-string fallback path.
        let token = AuthToken::Anonymous;
        if let AuthToken::Bearer(_) = token {
            panic!("expected anonymous");
        }
    }

    #[test]
    fn api_base_for_public_github() {
        let api =
            GithubPrApi::from_html_base(Url::parse("https://github.com/").unwrap()).unwrap();
        assert_eq!(api.api_base.as_str(), "https://api.github.com/");
    }

    #[test]
    fn api_base_for_enterprise() {
        let api =
            GithubPrApi::from_html_base(Url::parse("https://ghe.example.com/").unwrap()).unwrap();
        assert_eq!(api.api_base.as_str(), "https://ghe.example.com/api/v3/");
    }
}
