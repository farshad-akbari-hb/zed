use std::sync::Arc;

use gpui::{
    AnyElement, App, Context, EventEmitter, FocusHandle, Focusable, ParentElement, Render,
    SharedString, Styled, Window,
};
use http_client::HttpClient;
use ui::{Color, Icon, IconName, IconSize, Label, LabelSize, prelude::*};
use workspace::item::Item;

use crate::github_pr::{
    ChangedFile, CheckRun, GithubPrApi, PrState, PullRequestDetail, PullRequestSummary,
};

pub struct PrDetailView {
    summary: PullRequestSummary,
    detail: Option<PullRequestDetail>,
    checks: Vec<CheckRun>,
    files: Vec<ChangedFile>,
    error: Option<SharedString>,
    focus_handle: FocusHandle,
}

pub struct LoadedPrDetail {
    pub summary: PullRequestSummary,
    pub detail: Option<PullRequestDetail>,
    pub checks: Vec<CheckRun>,
    pub files: Vec<ChangedFile>,
    pub error: Option<SharedString>,
}

impl PrDetailView {
    pub async fn fetch(
        summary: PullRequestSummary,
        api: GithubPrApi,
        owner: Arc<str>,
        repo: Arc<str>,
        http_client: Arc<dyn HttpClient>,
    ) -> LoadedPrDetail {
        let token = api.auth_from_env();
        let detail = api
            .fetch_pull_request(&owner, &repo, summary.number, &token, &http_client)
            .await;
        let head_sha = detail
            .as_ref()
            .map(|d| d.summary.head_sha.clone())
            .unwrap_or_else(|_| summary.head_sha.clone());

        let checks = api
            .fetch_check_runs(&owner, &repo, &head_sha, &token, &http_client)
            .await
            .unwrap_or_default();
        let files = api
            .fetch_changed_files(&owner, &repo, summary.number, &token, &http_client)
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
            error,
        }
    }

    pub fn from_loaded(loaded: LoadedPrDetail, cx: &mut Context<Self>) -> Self {
        Self {
            summary: loaded.summary,
            detail: loaded.detail,
            checks: loaded.checks,
            files: loaded.files,
            error: loaded.error,
            focus_handle: cx.focus_handle(),
        }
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
                Label::new(format!(
                    "#{} {}",
                    self.summary.number, self.summary.title
                ))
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
        let mut list = v_flex().gap_0p5();
        list = list.child(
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
        let mut list = v_flex().gap_0p5();
        list = list.child(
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

    fn render_error(&self) -> Option<AnyElement> {
        self.error.as_ref().map(|err| {
            div()
                .px_4()
                .py_2()
                .child(Label::new(err.clone()).color(Color::Error).size(LabelSize::Small))
                .into_any_element()
        })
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
    fn render(&mut self, _window: &mut Window, _cx: &mut Context<Self>) -> impl IntoElement {
        v_flex()
            .id("pr-detail-view")
            .track_focus(&self.focus_handle)
            .size_full()
            .child(self.render_header())
            .when_some(self.render_error(), |parent, err| parent.child(err))
            .child(self.render_body())
            .child(self.render_checks())
            .child(self.render_files())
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
