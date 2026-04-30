mod auth;
mod checkout;
mod github_pr;
mod oauth;
mod pr_detail;
mod pr_panel_settings;

use std::sync::Arc;

use anyhow::Result;
use gpui::{
    Action, AnyElement, App, AppContext as _, AsyncWindowContext, Context, Div, Entity,
    EventEmitter, FocusHandle, Focusable, ParentElement, Pixels, Render, ScrollStrategy,
    SharedString, Stateful, Styled, Subscription, Task, UniformListScrollHandle, WeakEntity,
    Window, actions, div, uniform_list,
};
use http_client::HttpClient;
use project::{Fs, Project, git_store::GitStoreEvent};
use settings::{Settings, SettingsStore};
use ui::{
    Color, FluentBuilder, Icon, IconButton, IconButtonShape, IconName, IconSize, Label, LabelSize,
    ListItem, ListItemSpacing, Tooltip, prelude::*,
};
use url::Url;
use workspace::{
    Workspace,
    dock::{DockPosition, Panel, PanelEvent},
};

pub use github_pr::{
    AuthToken, ChangedFile, CheckRun, GithubPrApi, PrState, PullRequestDetail, PullRequestSummary,
};
pub use pr_panel_settings::{PrListFilter, PrPanelSettings};

use crate::pr_detail::{PrDetailContext, PrDetailView};

actions!(
    pr_panel,
    [
        /// Toggles the pull request panel.
        Toggle,
        /// Toggles focus on the pull request panel.
        ToggleFocus,
        /// Refreshes the pull request list.
        Refresh,
        /// Opens the selected pull request in the browser.
        OpenInBrowser,
        /// Selects the next pull request in the list.
        SelectNext,
        /// Selects the previous pull request in the list.
        SelectPrevious,
        /// Fetches and checks out the selected pull request as a local branch.
        Checkout,
        /// Sign in to GitHub to enable authenticated requests, posting comments, and reviewing PRs.
        SignIn,
        /// Sign out of GitHub and forget the stored token.
        SignOut,
    ]
);

pub fn init(cx: &mut App) {
    PrPanelSettings::register(cx);
    cx.observe_new(|workspace: &mut Workspace, _, _| {
        register(workspace);
    })
    .detach();
}

fn register(workspace: &mut Workspace) {
    workspace.register_action(|workspace, _: &Toggle, window, cx| {
        if !workspace.toggle_panel_focus::<PrPanel>(window, cx) {
            workspace.close_panel::<PrPanel>(window, cx);
        }
    });
    workspace.register_action(|workspace, _: &ToggleFocus, window, cx| {
        workspace.toggle_panel_focus::<PrPanel>(window, cx);
    });
}

pub struct PrPanel {
    workspace: WeakEntity<Workspace>,
    project: Entity<Project>,
    http_client: Arc<dyn HttpClient>,
    fs: Arc<dyn Fs>,
    focus_handle: FocusHandle,
    scroll_handle: UniformListScrollHandle,

    state: PanelState,
    filter: PrListFilter,
    prs: Vec<PullRequestSummary>,
    selected_index: Option<usize>,
    loading: bool,
    error: Option<SharedString>,
    auth_token: AuthToken,

    refresh_task: Option<Task<()>>,
    _subscriptions: Vec<Subscription>,
}

#[derive(Debug, Clone)]
enum PanelState {
    NoRepository,
    UnsupportedRemote(SharedString),
    GitHub {
        api: GithubPrApi,
        owner: Arc<str>,
        repo: Arc<str>,
    },
}

impl PrPanel {
    pub async fn load(
        workspace: WeakEntity<Workspace>,
        mut cx: AsyncWindowContext,
    ) -> Result<Entity<Self>> {
        workspace.update_in(&mut cx, |workspace, window, cx| Self::new(workspace, window, cx))
    }

    fn new(
        workspace: &mut Workspace,
        window: &mut Window,
        cx: &mut Context<Workspace>,
    ) -> Entity<Self> {
        let project = workspace.project().clone();
        let fs = workspace.app_state().fs.clone();
        let http_client: Arc<dyn HttpClient> = workspace.client().http_client();
        let workspace_handle = cx.entity().downgrade();

        cx.new(|cx| {
            let focus_handle = cx.focus_handle();

            let mut subscriptions = Vec::new();
            let git_store = project.read(cx).git_store().clone();
            subscriptions.push(cx.subscribe_in(
                &git_store,
                window,
                |this: &mut Self, _git_store, event, window, cx| match event {
                    GitStoreEvent::ActiveRepositoryChanged(_)
                    | GitStoreEvent::RepositoryAdded
                    | GitStoreEvent::RepositoryRemoved(_) => {
                        this.refresh_state_and_data(window, cx);
                    }
                    _ => {}
                },
            ));
            subscriptions.push(cx.observe_global::<SettingsStore>(|_, cx| cx.notify()));

            let filter = PrPanelSettings::get_global(cx).default_filter;
            let auth_token = AuthToken::from_env_or_anonymous();

            let mut this = Self {
                workspace: workspace_handle,
                project,
                http_client,
                fs,
                focus_handle,
                scroll_handle: UniformListScrollHandle::new(),
                state: PanelState::NoRepository,
                filter,
                prs: Vec::new(),
                selected_index: None,
                loading: false,
                error: None,
                auth_token,
                refresh_task: None,
                _subscriptions: subscriptions,
            };
            this.refresh_state_and_data(window, cx);
            this
        })
    }

    fn refresh_state_and_data(&mut self, _window: &mut Window, cx: &mut Context<Self>) {
        self.recompute_state(cx);
        self.refresh_internal(cx);
    }

    fn recompute_state(&mut self, cx: &mut Context<Self>) {
        let active_repo = self.project.read(cx).active_repository(cx);
        let new_state = match active_repo {
            None => PanelState::NoRepository,
            Some(repo) => {
                let snapshot = repo.read(cx);
                let remote_url = snapshot
                    .remote_origin_url
                    .clone()
                    .or_else(|| snapshot.remote_upstream_url.clone());
                match remote_url {
                    None => PanelState::NoRepository,
                    Some(url) => match parse_github_remote(&url) {
                        Some((api, owner, repo)) => PanelState::GitHub { api, owner, repo },
                        None => PanelState::UnsupportedRemote(url.into()),
                    },
                }
            }
        };
        let host_changed = match (&self.state, &new_state) {
            (
                PanelState::GitHub { api: a, .. },
                PanelState::GitHub { api: b, .. },
            ) => a.html_base != b.html_base,
            (PanelState::GitHub { .. }, _) | (_, PanelState::GitHub { .. }) => true,
            _ => false,
        };
        self.state = new_state;
        self.prs.clear();
        self.selected_index = None;
        self.error = None;

        if host_changed {
            self.reload_auth_token(cx);
        }
    }

    fn reload_auth_token(&mut self, cx: &mut Context<Self>) {
        let host_base = match &self.state {
            PanelState::GitHub { api, .. } => api.html_base.clone(),
            _ => return,
        };
        let provider = zed_credentials_provider::global(cx);
        let panel = cx.weak_entity();
        cx.spawn(async move |_, cx| {
            auth::migrate_env_token_if_needed(provider.clone(), &host_base, cx).await;
            let token = auth::read_token(provider, &host_base, cx)
                .await
                .ok()
                .flatten();
            let new_token = token.unwrap_or(AuthToken::Anonymous);
            let _ = panel.update(cx, |this, cx| {
                let was_anonymous = matches!(this.auth_token, AuthToken::Anonymous);
                let is_now_anonymous = matches!(new_token, AuthToken::Anonymous);
                this.auth_token = new_token;
                cx.notify();
                if was_anonymous != is_now_anonymous {
                    this.refresh_internal(cx);
                }
            });
        })
        .detach();
    }

    fn refresh(&mut self, _window: &mut Window, cx: &mut Context<Self>) {
        self.refresh_internal(cx);
    }

    fn refresh_internal(&mut self, cx: &mut Context<Self>) {
        let (api, owner, repo) = match &self.state {
            PanelState::GitHub { api, owner, repo } => {
                (api.clone(), owner.clone(), repo.clone())
            }
            _ => {
                self.refresh_task = None;
                cx.notify();
                return;
            }
        };

        self.loading = true;
        self.error = None;
        cx.notify();

        let filter = self.filter;
        let http = self.http_client.clone();
        let token = self.auth_token.clone();
        self.refresh_task = Some(cx.spawn(async move |this, cx| {
            let result = api
                .list_pull_requests(&owner, &repo, filter, 1, 50, &token, &http)
                .await;
            this.update(cx, |this, cx| {
                this.loading = false;
                match result {
                    Ok(prs) => {
                        this.prs = prs;
                        this.selected_index = if this.prs.is_empty() { None } else { Some(0) };
                        this.error = None;
                    }
                    Err(err) => {
                        log::error!("failed to list pull requests: {err:#}");
                        this.error = Some(format!("{err}").into());
                        this.prs.clear();
                        this.selected_index = None;
                    }
                }
                cx.notify();
            })
            .ok();
        }));
    }

    fn set_filter(&mut self, filter: PrListFilter, _window: &mut Window, cx: &mut Context<Self>) {
        if self.filter == filter {
            return;
        }
        self.filter = filter;
        self.refresh_internal(cx);
    }

    fn open_selected_in_browser(
        &mut self,
        _: &OpenInBrowser,
        _window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if let Some(pr) = self.selected_index.and_then(|i| self.prs.get(i)) {
            cx.open_url(pr.url.as_str());
        }
    }

    fn sign_in(&mut self, _: &SignIn, window: &mut Window, cx: &mut Context<Self>) {
        let (host_base, _api) = match &self.state {
            PanelState::GitHub { api, .. } => (api.html_base.clone(), api.clone()),
            _ => {
                self.error = Some("Open a GitHub repository to sign in.".into());
                cx.notify();
                return;
            }
        };
        let client_id = match auth::resolve_client_id(None) {
            Some(id) => id,
            None => {
                self.error = Some(
                    "No GitHub OAuth client_id is configured. Use a personal access token instead."
                        .into(),
                );
                cx.notify();
                // Still surface the modal so users can paste a PAT.
                String::new()
            }
        };
        let flow = if host_base.host_str() == Some("github.com") {
            oauth::DeviceFlow::for_github_com(client_id)
        } else {
            oauth::DeviceFlow::for_enterprise(host_base.clone(), client_id)
        };
        let credentials = zed_credentials_provider::global(cx);
        let http = self.http_client.clone();
        let workspace_handle = self.workspace.clone();
        let panel = cx.weak_entity();
        let on_signed_in = std::sync::Arc::new(move |token: AuthToken, cx: &mut App| {
            let _ = panel.update(cx, |this, cx| {
                this.auth_token = token;
                this.refresh_internal(cx);
                cx.notify();
            });
        });
        let _ = workspace_handle.update(cx, |workspace, cx| {
            auth::SignInModal::deploy(
                workspace,
                flow,
                host_base,
                http,
                credentials,
                on_signed_in,
                window,
                cx,
            );
        });
    }

    fn sign_out(&mut self, _: &SignOut, _window: &mut Window, cx: &mut Context<Self>) {
        let host_base = match &self.state {
            PanelState::GitHub { api, .. } => api.html_base.clone(),
            _ => return,
        };
        let credentials = zed_credentials_provider::global(cx);
        let panel = cx.weak_entity();
        cx.spawn(async move |_, cx| {
            let _ = auth::delete_token(credentials, &host_base, cx).await;
            let _ = panel.update(cx, |this, cx| {
                this.auth_token = AuthToken::Anonymous;
                cx.notify();
            });
        })
        .detach();
    }

    fn checkout_selected(&mut self, _: &Checkout, window: &mut Window, cx: &mut Context<Self>) {
        let Some(pr) = self
            .selected_index
            .and_then(|i| self.prs.get(i))
            .cloned()
        else {
            return;
        };
        self.checkout_pr(pr, window, cx);
    }

    fn checkout_pr(
        &mut self,
        pr: PullRequestSummary,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some(repo) = self.project.read(cx).active_repository(cx) else {
            self.error = Some("No active repository to check out into.".into());
            cx.notify();
            return;
        };
        let work_directory = repo.read(cx).work_directory_abs_path.clone();
        let workspace = self.workspace.clone();

        let pr_number = pr.number;
        cx.spawn_in(window, async move |this, cx| {
            let result =
                checkout::checkout_pull_request(repo, work_directory, pr_number, "origin", cx)
                    .await;
            match result {
                Ok(branch_name) => {
                    let _ = workspace.update(cx, |workspace, cx| {
                        let toast = notifications::status_toast::StatusToast::new(
                            format!("Checked out PR #{pr_number} as {branch_name}"),
                            cx,
                            |this, _cx| {
                                this.icon(
                                    Icon::new(IconName::GitBranch)
                                        .size(IconSize::Small)
                                        .color(Color::Muted),
                                )
                            },
                        );
                        workspace.toggle_status_toast(toast, cx);
                    });
                }
                Err(err) => {
                    log::error!("checkout PR #{pr_number} failed: {err:#}");
                    let _ = this.update(cx, |this, cx| {
                        this.error = Some(format!("Checkout failed: {err}").into());
                        cx.notify();
                    });
                }
            }
        })
        .detach();
    }

    fn select_next(&mut self, _: &SelectNext, _window: &mut Window, cx: &mut Context<Self>) {
        if self.prs.is_empty() {
            return;
        }
        let next = match self.selected_index {
            Some(i) if i + 1 < self.prs.len() => i + 1,
            Some(_) => return,
            None => 0,
        };
        self.selected_index = Some(next);
        self.scroll_handle
            .scroll_to_item(next, ScrollStrategy::Top);
        cx.notify();
    }

    fn select_previous(
        &mut self,
        _: &SelectPrevious,
        _window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if self.prs.is_empty() {
            return;
        }
        let next = match self.selected_index {
            Some(i) if i > 0 => i - 1,
            Some(_) | None => return,
        };
        self.selected_index = Some(next);
        self.scroll_handle
            .scroll_to_item(next, ScrollStrategy::Top);
        cx.notify();
    }

    fn open_pr_detail(
        &mut self,
        pr: PullRequestSummary,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let (api, owner, repo) = match &self.state {
            PanelState::GitHub { api, owner, repo } => (api.clone(), owner.clone(), repo.clone()),
            _ => return,
        };
        let workspace = self.workspace.clone();
        let http = self.http_client.clone();
        let auth_token = self.auth_token.clone();
        cx.spawn_in(window, async move |_this, cx| {
            let ctx = PrDetailContext {
                api,
                owner,
                repo,
                http_client: http,
                auth_token,
            };
            let loaded = PrDetailView::fetch(pr, &ctx).await;
            workspace
                .update_in(cx, |workspace, window, cx| {
                    let item = cx.new(|cx| PrDetailView::from_loaded(loaded, ctx, window, cx));
                    workspace.add_item_to_active_pane(Box::new(item), None, true, window, cx);
                })
                .ok();
        })
        .detach();
    }

    fn render_filter_bar(&self, _window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let current = self.filter;
        let chip = |label: &'static str, value: PrListFilter| {
            let active = current == value;
            panel::panel_button(label)
                .toggle_state(active)
                .label_size(LabelSize::XSmall)
                .on_click(cx.listener(move |this, _, window, cx| {
                    this.set_filter(value, window, cx);
                }))
        };

        h_flex()
            .gap_1()
            .px_2()
            .py_1()
            .child(chip("Open", PrListFilter::Open))
            .child(chip("Closed", PrListFilter::Closed))
            .child(chip("All", PrListFilter::All))
            .child(div().flex_1())
            .child(
                IconButton::new("pr-panel-refresh", IconName::ArrowCircle)
                    .icon_size(IconSize::Small)
                    .shape(IconButtonShape::Square)
                    .tooltip(Tooltip::text("Refresh"))
                    .on_click(cx.listener(|this, _, window, cx| this.refresh(window, cx))),
            )
    }

    fn render_status_row(&self, _cx: &mut Context<Self>) -> Option<AnyElement> {
        let label_color = Color::Muted;
        let message: SharedString = match &self.state {
            PanelState::NoRepository => "No GitHub remote in this repository.".into(),
            PanelState::UnsupportedRemote(url) => {
                format!("Remote is not a GitHub repository: {url}").into()
            }
            PanelState::GitHub { .. } => {
                if self.loading {
                    "Loading pull requests…".into()
                } else if let Some(err) = &self.error {
                    err.clone()
                } else if self.prs.is_empty() {
                    "No pull requests match the current filter.".into()
                } else {
                    return None;
                }
            }
        };
        Some(
            div()
                .px_3()
                .py_2()
                .child(Label::new(message).color(label_color).size(LabelSize::Small))
                .into_any_element(),
        )
    }

    fn render_pr_list(&self, _window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let count = self.prs.len();
        uniform_list(
            "pr_panel_list",
            count,
            cx.processor(|this, range: std::ops::Range<usize>, _window, cx| {
                let mut items = Vec::with_capacity(range.end - range.start);
                for ix in range {
                    if let Some(pr) = this.prs.get(ix) {
                        items.push(this.render_pr_row(ix, pr.clone(), cx));
                    }
                }
                items
            }),
        )
        .size_full()
        .flex_grow()
        .track_scroll(&self.scroll_handle)
    }

    fn render_pr_row(
        &self,
        ix: usize,
        pr: PullRequestSummary,
        cx: &mut Context<Self>,
    ) -> Stateful<Div> {
        let selected = self.selected_index == Some(ix);
        let state_icon = pr_state_icon(&pr);

        let title = pr.title.clone();
        let number = pr.number;
        let author = pr.author_login.clone();

        div()
            .id(("pr-row", ix))
            .child(
                ListItem::new(("pr-list-item", ix))
                    .toggle_state(selected)
                    .spacing(ListItemSpacing::Sparse)
                    .start_slot(state_icon)
                    .child(
                        v_flex()
                            .flex_1()
                            .gap_0p5()
                            .child(
                                Label::new(format!("#{number} {title}"))
                                    .size(LabelSize::Small)
                                    .truncate(),
                            )
                            .child(
                                Label::new(format!("by {author}"))
                                    .size(LabelSize::XSmall)
                                    .color(Color::Muted),
                            ),
                    )
                    .on_click(cx.listener(move |this, _, window, cx| {
                        this.selected_index = Some(ix);
                        this.open_pr_detail(pr.clone(), window, cx);
                        cx.notify();
                    })),
            )
    }
}

fn pr_state_icon(pr: &PullRequestSummary) -> Icon {
    let (name, color) = match (&pr.state, pr.draft) {
        (PrState::Merged, _) => (IconName::Check, Color::Accent),
        (PrState::Closed, _) => (IconName::XCircle, Color::Error),
        (PrState::Open, true) => (IconName::Circle, Color::Muted),
        (PrState::Open, false) => (IconName::PullRequest, Color::Success),
    };
    Icon::new(name).size(IconSize::Small).color(color)
}

fn parse_github_remote(url: &str) -> Option<(GithubPrApi, Arc<str>, Arc<str>)> {
    use git::RemoteUrl;
    use std::str::FromStr;

    let parsed = RemoteUrl::from_str(url).ok()?;
    let host = parsed.host_str()?;
    let mut path_segments = parsed.path_segments()?;
    let mut owner = path_segments.next()?;
    if owner.is_empty() {
        owner = path_segments.next()?;
    }
    let repo = path_segments.next()?.trim_end_matches(".git");
    if owner.is_empty() || repo.is_empty() {
        return None;
    }

    let html_base = if host == "github.com" {
        Url::parse("https://github.com/").ok()?
    } else if host.contains("github") {
        Url::parse(&format!("https://{host}/")).ok()?
    } else {
        return None;
    };
    let api = GithubPrApi::from_html_base(html_base).ok()?;
    Some((api, Arc::from(owner), Arc::from(repo)))
}

impl Render for PrPanel {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        v_flex()
            .id("pr_panel")
            .key_context("PrPanel")
            .track_focus(&self.focus_handle)
            .on_action(cx.listener(Self::open_selected_in_browser))
            .on_action(cx.listener(Self::select_next))
            .on_action(cx.listener(Self::select_previous))
            .on_action(cx.listener(Self::checkout_selected))
            .on_action(cx.listener(Self::sign_in))
            .on_action(cx.listener(Self::sign_out))
            .on_action(cx.listener(|this, _: &Refresh, window, cx| this.refresh(window, cx)))
            .size_full()
            .child(self.render_filter_bar(window, cx))
            .when_some(self.render_status_row(cx), |parent, status| parent.child(status))
            .when(matches!(self.state, PanelState::GitHub { .. }) && !self.prs.is_empty(),
                |parent| parent.child(self.render_pr_list(window, cx)))
    }
}

impl Focusable for PrPanel {
    fn focus_handle(&self, _cx: &App) -> FocusHandle {
        self.focus_handle.clone()
    }
}

impl EventEmitter<PanelEvent> for PrPanel {}

impl Panel for PrPanel {
    fn persistent_name() -> &'static str {
        "PrPanel"
    }

    fn panel_key() -> &'static str {
        "PrPanel"
    }

    fn position(&self, _: &Window, cx: &App) -> DockPosition {
        match PrPanelSettings::get_global(cx).dock {
            settings::DockSide::Left => DockPosition::Left,
            settings::DockSide::Right => DockPosition::Right,
        }
    }

    fn position_is_valid(&self, position: DockPosition) -> bool {
        matches!(position, DockPosition::Left | DockPosition::Right)
    }

    fn set_position(&mut self, position: DockPosition, _: &mut Window, cx: &mut Context<Self>) {
        settings::update_settings_file(self.fs.clone(), cx, move |settings, _| {
            let dock = match position {
                DockPosition::Right => settings::DockSide::Right,
                _ => settings::DockSide::Left,
            };
            settings.pr_panel.get_or_insert_default().dock = Some(dock);
        });
    }

    fn default_size(&self, _: &Window, cx: &App) -> Pixels {
        PrPanelSettings::get_global(cx).default_width
    }

    fn icon(&self, _: &Window, cx: &App) -> Option<IconName> {
        PrPanelSettings::get_global(cx)
            .button
            .then_some(IconName::PullRequest)
    }

    fn icon_tooltip(&self, _: &Window, _: &App) -> Option<&'static str> {
        Some("Pull Request Panel")
    }

    fn toggle_action(&self) -> Box<dyn Action> {
        Box::new(ToggleFocus)
    }

    fn activation_priority(&self) -> u32 {
        7
    }
}
