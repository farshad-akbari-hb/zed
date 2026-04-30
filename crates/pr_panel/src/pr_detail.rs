use std::sync::Arc;

use editor::Editor;
use gpui::{
    AnyElement, App, Context, Entity, EventEmitter, FocusHandle, Focusable, ParentElement, Render,
    SharedString, Styled, Task, Window,
};
use http_client::HttpClient;
use ui::{
    Button, ButtonStyle, Color, Icon, IconName, IconSize, Label, LabelSize, prelude::*,
};
use workspace::item::Item;

use crate::github_pr::{
    AuthToken, ChangedFile, CheckRun, GithubPrApi, IssueComment, PrState, PullRequestDetail,
    PullRequestSummary, Review, ReviewComment, ReviewEvent,
};

pub struct PrDetailView {
    summary: PullRequestSummary,
    detail: Option<PullRequestDetail>,
    checks: Vec<CheckRun>,
    files: Vec<ChangedFile>,
    reviews: Vec<Review>,
    issue_comments: Vec<IssueComment>,
    review_comments: Vec<ReviewComment>,
    pending_post: Option<SharedString>,
    error: Option<SharedString>,

    api: GithubPrApi,
    owner: Arc<str>,
    repo: Arc<str>,
    http_client: Arc<dyn HttpClient>,
    auth_token: AuthToken,

    reply_editor: Entity<Editor>,
    submit_task: Option<Task<()>>,
    focus_handle: FocusHandle,
}

pub struct LoadedPrDetail {
    pub summary: PullRequestSummary,
    pub detail: Option<PullRequestDetail>,
    pub checks: Vec<CheckRun>,
    pub files: Vec<ChangedFile>,
    pub reviews: Vec<Review>,
    pub issue_comments: Vec<IssueComment>,
    pub review_comments: Vec<ReviewComment>,
    pub error: Option<SharedString>,
}

pub struct PrDetailContext {
    pub api: GithubPrApi,
    pub owner: Arc<str>,
    pub repo: Arc<str>,
    pub http_client: Arc<dyn HttpClient>,
    pub auth_token: AuthToken,
}

impl PrDetailView {
    pub async fn fetch(summary: PullRequestSummary, ctx: &PrDetailContext) -> LoadedPrDetail {
        let detail = ctx
            .api
            .fetch_pull_request(&ctx.owner, &ctx.repo, summary.number, &ctx.auth_token, &ctx.http_client)
            .await;
        let head_sha = detail
            .as_ref()
            .map(|d| d.summary.head_sha.clone())
            .unwrap_or_else(|_| summary.head_sha.clone());

        let checks = ctx
            .api
            .fetch_check_runs(&ctx.owner, &ctx.repo, &head_sha, &ctx.auth_token, &ctx.http_client)
            .await
            .unwrap_or_default();
        let files = ctx
            .api
            .fetch_changed_files(&ctx.owner, &ctx.repo, summary.number, &ctx.auth_token, &ctx.http_client)
            .await
            .unwrap_or_default();
        let reviews = ctx
            .api
            .fetch_reviews(&ctx.owner, &ctx.repo, summary.number, &ctx.auth_token, &ctx.http_client)
            .await
            .unwrap_or_default();
        let issue_comments = ctx
            .api
            .fetch_issue_comments(&ctx.owner, &ctx.repo, summary.number, &ctx.auth_token, &ctx.http_client)
            .await
            .unwrap_or_default();
        let review_comments = ctx
            .api
            .fetch_review_comments(&ctx.owner, &ctx.repo, summary.number, &ctx.auth_token, &ctx.http_client)
            .await
            .unwrap_or_default();

        let (detail, error) = match detail {
            Ok(d) => (Some(d), None),
            Err(err) => (None, Some(format!("{err}").into())),
        };
        LoadedPrDetail {
            summary,
            detail,
            checks,
            files,
            reviews,
            issue_comments,
            review_comments,
            error,
        }
    }

    pub fn from_loaded(
        loaded: LoadedPrDetail,
        ctx: PrDetailContext,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Self {
        let reply_editor = cx.new(|cx| {
            let mut editor = Editor::auto_height(2, 8, window, cx);
            editor.set_placeholder_text("Leave a comment…", window, cx);
            editor
        });
        Self {
            summary: loaded.summary,
            detail: loaded.detail,
            checks: loaded.checks,
            files: loaded.files,
            reviews: loaded.reviews,
            issue_comments: loaded.issue_comments,
            review_comments: loaded.review_comments,
            pending_post: None,
            error: loaded.error,
            api: ctx.api,
            owner: ctx.owner,
            repo: ctx.repo,
            http_client: ctx.http_client,
            auth_token: ctx.auth_token,
            reply_editor,
            submit_task: None,
            focus_handle: cx.focus_handle(),
        }
    }

    fn submit_comment(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let body = self.reply_editor.read(cx).text(cx);
        if body.trim().is_empty() {
            self.error = Some("Comment is empty.".into());
            cx.notify();
            return;
        }
        if matches!(self.auth_token, AuthToken::Anonymous) {
            self.error = Some("Sign in to GitHub to post comments.".into());
            cx.notify();
            return;
        }
        self.pending_post = Some(body.clone().into());
        self.error = None;
        cx.notify();

        let api = self.api.clone();
        let owner = self.owner.clone();
        let repo = self.repo.clone();
        let number = self.summary.number;
        let token = self.auth_token.clone();
        let http = self.http_client.clone();
        self.submit_task = Some(cx.spawn_in(window, async move |this, cx| {
            let result = api
                .post_issue_comment(&owner, &repo, number, body, &token, &http)
                .await;
            let _ = this.update_in(cx, |this, window, cx| {
                this.pending_post = None;
                match result {
                    Ok(comment) => {
                        this.issue_comments.push(comment);
                        this.reply_editor.update(cx, |editor, cx| {
                            editor.set_text("", window, cx);
                        });
                    }
                    Err(err) => {
                        this.error = Some(format!("Comment failed: {err}").into());
                    }
                }
                this.submit_task = None;
                cx.notify();
            });
        }));
    }

    fn submit_review_event(
        &mut self,
        event: ReviewEvent,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if matches!(self.auth_token, AuthToken::Anonymous) {
            self.error = Some("Sign in to GitHub to submit reviews.".into());
            cx.notify();
            return;
        }
        let body = self.reply_editor.read(cx).text(cx);
        if matches!(event, ReviewEvent::RequestChanges) && body.trim().is_empty() {
            self.error = Some("Request changes requires a body.".into());
            cx.notify();
            return;
        }
        self.pending_post = Some(format!("Submitting review ({})…", event_label(event)).into());
        self.error = None;
        cx.notify();

        let api = self.api.clone();
        let owner = self.owner.clone();
        let repo = self.repo.clone();
        let number = self.summary.number;
        let token = self.auth_token.clone();
        let http = self.http_client.clone();
        let commit_id = self
            .detail
            .as_ref()
            .map(|d| d.summary.head_sha.clone())
            .or_else(|| Some(self.summary.head_sha.clone()));
        self.submit_task = Some(cx.spawn_in(window, async move |this, cx| {
            let result = api
                .submit_review(&owner, &repo, number, event, body, commit_id, &token, &http)
                .await;
            let _ = this.update_in(cx, |this, window, cx| {
                this.pending_post = None;
                match result {
                    Ok(review) => {
                        this.reviews.push(review);
                        this.reply_editor.update(cx, |editor, cx| {
                            editor.set_text("", window, cx);
                        });
                    }
                    Err(err) => {
                        this.error = Some(format!("Review failed: {err}").into());
                    }
                }
                this.submit_task = None;
                cx.notify();
            });
        }));
    }

    fn render_header(&self) -> AnyElement {
        let state_label = match (&self.summary.state, self.summary.draft) {
            (PrState::Merged, _) => ("Merged", Color::Accent),
            (PrState::Closed, _) => ("Closed", Color::Error),
            (PrState::Open, true) => ("Draft", Color::Muted),
            (PrState::Open, false) => ("Open", Color::Success),
        };

        v_flex()
            .px_4()
            .py_3()
            .gap_1()
            .child(
                Label::new(format!("#{} {}", self.summary.number, self.summary.title))
                    .size(LabelSize::Large),
            )
            .child(
                h_flex()
                    .gap_2()
                    .child(
                        Label::new(state_label.0)
                            .size(LabelSize::Small)
                            .color(state_label.1),
                    )
                    .child(
                        Label::new(format!("by {}", self.summary.author_login))
                            .size(LabelSize::Small)
                            .color(Color::Muted),
                    )
                    .child(
                        Label::new(format!(
                            "{} ← {}",
                            self.summary.base_ref, self.summary.head_ref
                        ))
                        .size(LabelSize::Small)
                        .color(Color::Muted),
                    ),
            )
            .into_any_element()
    }

    fn render_body(&self) -> AnyElement {
        let body = self
            .detail
            .as_ref()
            .map(|d| d.body_markdown.as_str())
            .unwrap_or("");
        let body = if body.trim().is_empty() {
            "(no description)".to_string()
        } else {
            body.to_string()
        };
        div()
            .px_4()
            .py_2()
            .child(Label::new(body).size(LabelSize::Small))
            .into_any_element()
    }

    fn render_checks(&self) -> AnyElement {
        if self.checks.is_empty() {
            return div().into_any_element();
        }
        let mut list = v_flex().gap_0p5().child(
            Label::new("Checks")
                .size(LabelSize::Small)
                .color(Color::Muted),
        );
        for check in &self.checks {
            let (icon, color) = check_icon(check);
            list = list.child(
                h_flex()
                    .gap_2()
                    .child(Icon::new(icon).size(IconSize::Small).color(color))
                    .child(Label::new(check.name.clone()).size(LabelSize::Small)),
            );
        }
        div().px_4().py_2().child(list).into_any_element()
    }

    fn render_files(&self) -> AnyElement {
        if self.files.is_empty() {
            return div().into_any_element();
        }
        let mut list = v_flex().gap_0p5().child(
            Label::new(format!("Changed files ({})", self.files.len()))
                .size(LabelSize::Small)
                .color(Color::Muted),
        );
        for file in &self.files {
            list = list.child(
                h_flex()
                    .gap_2()
                    .child(
                        Label::new(file.path.clone())
                            .size(LabelSize::Small)
                            .truncate(),
                    )
                    .child(
                        Label::new(format!("+{} -{}", file.additions, file.deletions))
                            .size(LabelSize::XSmall)
                            .color(Color::Muted),
                    ),
            );
        }
        div().px_4().py_2().child(list).into_any_element()
    }

    fn render_conversation(&self) -> AnyElement {
        let mut list = v_flex().gap_2().child(
            Label::new(format!(
                "Conversation ({})",
                self.issue_comments.len() + self.reviews.len() + self.review_comments.len()
            ))
            .size(LabelSize::Small)
            .color(Color::Muted),
        );

        for comment in &self.issue_comments {
            list = list.child(comment_row(&comment.author_login, "commented", &comment.body));
        }
        for review in &self.reviews {
            let action = match review.state.as_str() {
                "APPROVED" => "approved",
                "CHANGES_REQUESTED" => "requested changes",
                "DISMISSED" => "dismissed review",
                _ => "reviewed",
            };
            list = list.child(comment_row(&review.author_login, action, &review.body));
        }
        for rc in &self.review_comments {
            let header = if rc.path.is_empty() {
                "commented".to_string()
            } else {
                format!("commented on {}", rc.path)
            };
            list = list.child(comment_row(&rc.author_login, &header, &rc.body));
        }

        div().px_4().py_2().child(list).into_any_element()
    }

    fn render_reply_box(&self, cx: &mut Context<Self>) -> AnyElement {
        let signed_in = matches!(self.auth_token, AuthToken::Bearer(_));
        let posting = self.submit_task.is_some();

        let mut row = v_flex()
            .gap_2()
            .px_4()
            .py_3()
            .child(
                Label::new(if signed_in {
                    "Reply"
                } else {
                    "Sign in to GitHub to comment or review"
                })
                .size(LabelSize::Small)
                .color(Color::Muted),
            )
            .child(
                div()
                    .border_1()
                    .border_color(cx.theme().colors().border)
                    .rounded_md()
                    .child(self.reply_editor.clone()),
            );

        if signed_in {
            row = row.child(
                h_flex()
                    .gap_2()
                    .child(
                        Button::new("pr-comment", "Comment")
                            .style(ButtonStyle::Filled)
                            .disabled(posting)
                            .on_click(cx.listener(|this, _, window, cx| {
                                this.submit_comment(window, cx);
                            })),
                    )
                    .child(
                        Button::new("pr-approve", "Approve")
                            .style(ButtonStyle::Outlined)
                            .disabled(posting)
                            .on_click(cx.listener(|this, _, window, cx| {
                                this.submit_review_event(ReviewEvent::Approve, window, cx);
                            })),
                    )
                    .child(
                        Button::new("pr-request-changes", "Request changes")
                            .style(ButtonStyle::Outlined)
                            .disabled(posting)
                            .on_click(cx.listener(|this, _, window, cx| {
                                this.submit_review_event(ReviewEvent::RequestChanges, window, cx);
                            })),
                    ),
            );
        }
        if let Some(pending) = &self.pending_post {
            row = row.child(
                Label::new(pending.clone())
                    .size(LabelSize::XSmall)
                    .color(Color::Muted),
            );
        }
        row.into_any_element()
    }

    fn render_error(&self) -> Option<AnyElement> {
        self.error.as_ref().map(|err| {
            div()
                .px_4()
                .py_2()
                .child(
                    Label::new(err.clone())
                        .color(Color::Error)
                        .size(LabelSize::Small),
                )
                .into_any_element()
        })
    }
}

fn comment_row(author: &str, action: &str, body: &str) -> AnyElement {
    let body = if body.trim().is_empty() {
        "(no body)".to_string()
    } else {
        body.to_string()
    };
    v_flex()
        .gap_0p5()
        .child(
            Label::new(format!("{author} {action}"))
                .size(LabelSize::Small)
                .color(Color::Muted),
        )
        .child(Label::new(body).size(LabelSize::Small))
        .into_any_element()
}

fn event_label(event: ReviewEvent) -> &'static str {
    match event {
        ReviewEvent::Comment => "comment",
        ReviewEvent::Approve => "approve",
        ReviewEvent::RequestChanges => "request changes",
    }
}

fn check_icon(check: &CheckRun) -> (IconName, Color) {
    if check.status != "completed" {
        return (IconName::Circle, Color::Muted);
    }
    match check.conclusion.as_deref() {
        Some("success") => (IconName::Check, Color::Success),
        Some("failure") | Some("timed_out") | Some("cancelled") => {
            (IconName::XCircle, Color::Error)
        }
        Some("neutral") | Some("skipped") => (IconName::Circle, Color::Muted),
        _ => (IconName::Circle, Color::Muted),
    }
}

impl Render for PrDetailView {
    fn render(&mut self, _window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        v_flex()
            .id("pr-detail-view")
            .track_focus(&self.focus_handle)
            .size_full()
            .child(self.render_header())
            .when_some(self.render_error(), |parent, err| parent.child(err))
            .child(self.render_body())
            .child(self.render_checks())
            .child(self.render_files())
            .child(self.render_conversation())
            .child(self.render_reply_box(cx))
    }
}

impl Focusable for PrDetailView {
    fn focus_handle(&self, _cx: &App) -> FocusHandle {
        self.focus_handle.clone()
    }
}

impl EventEmitter<()> for PrDetailView {}

impl Item for PrDetailView {
    type Event = ();

    fn tab_icon(&self, _: &Window, _: &App) -> Option<Icon> {
        Some(Icon::new(IconName::PullRequest))
    }

    fn tab_content_text(&self, _detail: usize, _cx: &App) -> SharedString {
        format!("PR #{}", self.summary.number).into()
    }
}
