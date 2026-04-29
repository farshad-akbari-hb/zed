use std::sync::Arc;

use anyhow::Result;
use credentials_provider::CredentialsProvider;
use editor::Editor;
use gpui::{
    ClickEvent, DismissEvent, Entity, EventEmitter, FocusHandle, Focusable, Render, Task,
    WeakEntity,
};
use http_client::HttpClient;
use ui::{Button, ButtonStyle, Color, Label, LabelSize, prelude::*};
use url::Url;
use workspace::{ModalView, Workspace};

use crate::github_pr::AuthToken;
use crate::oauth::{
    DeviceCodeResponse, DeviceFlow, OAuthToken, compiled_client_id, credentials_url_for,
    credentials_username,
};

const KEYCHAIN_USERNAME_OAUTH: &str = "oauth";

/// Read a stored token for the given GitHub host.
pub async fn read_token(
    provider: Arc<dyn CredentialsProvider>,
    host_base: &Url,
    cx: &gpui::AsyncApp,
) -> Result<Option<AuthToken>> {
    let key = credentials_url_for(host_base);
    let creds = provider.read_credentials(&key, cx).await?;
    Ok(creds.and_then(|(_, bytes)| {
        std::str::from_utf8(&bytes)
            .ok()
            .map(|s| AuthToken::Bearer(s.to_string()))
    }))
}

pub async fn write_token(
    provider: Arc<dyn CredentialsProvider>,
    host_base: &Url,
    token: &str,
    cx: &gpui::AsyncApp,
) -> Result<()> {
    let key = credentials_url_for(host_base);
    provider
        .write_credentials(&key, KEYCHAIN_USERNAME_OAUTH, token.as_bytes(), cx)
        .await
}

pub async fn delete_token(
    provider: Arc<dyn CredentialsProvider>,
    host_base: &Url,
    cx: &gpui::AsyncApp,
) -> Result<()> {
    let key = credentials_url_for(host_base);
    provider.delete_credentials(&key, cx).await
}

/// Migrate `GITHUB_TOKEN` env var into the credentials store on first launch.
/// No-op when env var is empty or a token is already stored.
pub async fn migrate_env_token_if_needed(
    provider: Arc<dyn CredentialsProvider>,
    host_base: &Url,
    cx: &gpui::AsyncApp,
) {
    let env_token = match std::env::var("GITHUB_TOKEN") {
        Ok(t) if !t.is_empty() => t,
        _ => return,
    };
    let key = credentials_url_for(host_base);
    if let Ok(Some(_)) = provider.read_credentials(&key, cx).await {
        return;
    }
    if let Err(err) = provider
        .write_credentials(&key, KEYCHAIN_USERNAME_OAUTH, env_token.as_bytes(), cx)
        .await
    {
        log::warn!("failed to migrate GITHUB_TOKEN to credentials store: {err:#}");
    }
}

#[derive(Debug)]
enum ModalState {
    AwaitingCode,
    Polling {
        user_code: String,
        verification_uri: Url,
    },
    Done,
    Failed(String),
}

/// The sign-in modal. Drives the device flow and persists the token via
/// `CredentialsProvider`.
pub struct SignInModal {
    workspace: WeakEntity<Workspace>,
    flow: DeviceFlow,
    host_base: Url,
    http_client: Arc<dyn HttpClient>,
    credentials: Arc<dyn CredentialsProvider>,
    state: ModalState,
    pat_editor: Entity<Editor>,
    polling_task: Option<Task<()>>,
    persist_task: Option<Task<()>>,
    focus_handle: FocusHandle,
    on_signed_in: Arc<dyn Fn(AuthToken, &mut App) + Send + Sync>,
}

impl SignInModal {
    pub fn deploy(
        workspace: &mut Workspace,
        flow: DeviceFlow,
        host_base: Url,
        http_client: Arc<dyn HttpClient>,
        credentials: Arc<dyn CredentialsProvider>,
        on_signed_in: Arc<dyn Fn(AuthToken, &mut App) + Send + Sync>,
        window: &mut Window,
        cx: &mut Context<Workspace>,
    ) {
        let workspace_weak = cx.weak_entity();
        workspace.toggle_modal(window, cx, |window, cx| {
            let pat_editor = cx.new(|cx| {
                let mut editor = Editor::single_line(window, cx);
                editor.set_placeholder_text("Or paste a personal access token", window, cx);
                editor
            });

            let mut modal = Self {
                workspace: workspace_weak,
                flow,
                host_base,
                http_client,
                credentials,
                state: ModalState::AwaitingCode,
                pat_editor,
                polling_task: None,
                persist_task: None,
                focus_handle: cx.focus_handle(),
                on_signed_in,
            };
            modal.start_flow(cx);
            modal
        });
    }

    fn start_flow(&mut self, cx: &mut Context<Self>) {
        let flow = self.flow.clone();
        let http = self.http_client.clone();
        cx.spawn(async move |this, cx| {
            let response = flow.request_device_code(&http).await;
            let _ = this.update(cx, |this, cx| match response {
                Ok(response) => {
                    this.state = ModalState::Polling {
                        user_code: response.user_code.clone(),
                        verification_uri: response.verification_uri.clone(),
                    };
                    cx.notify();
                    this.start_polling(response, cx);
                }
                Err(err) => {
                    this.state = ModalState::Failed(format!("Couldn't request device code: {err}"));
                    cx.notify();
                }
            });
        })
        .detach();
    }

    fn start_polling(&mut self, response: DeviceCodeResponse, cx: &mut Context<Self>) {
        let flow = self.flow.clone();
        let http = self.http_client.clone();
        let executor = cx.background_executor().clone();
        let device_code = response.device_code.clone();
        let interval = response.interval;
        self.polling_task = Some(cx.spawn(async move |this, cx| {
            let token = flow
                .poll_for_token(&device_code, interval, &http, executor)
                .await;
            let _ = this.update(cx, |this, cx| match token {
                Ok(token) => {
                    this.state = ModalState::Done;
                    this.persist_and_finish(token, cx);
                }
                Err(err) => {
                    this.state = ModalState::Failed(format!("{err}"));
                    cx.notify();
                }
            });
        }));
    }

    fn use_pat(&mut self, _: &ClickEvent, _window: &mut Window, cx: &mut Context<Self>) {
        let pat = self.pat_editor.read(cx).text(cx).trim().to_string();
        if pat.is_empty() {
            self.state = ModalState::Failed("Personal access token is empty.".into());
            cx.notify();
            return;
        }
        let token = OAuthToken {
            access_token: pat,
            scopes: vec!["pat".into()],
        };
        self.state = ModalState::Done;
        self.persist_and_finish(token, cx);
    }

    fn persist_and_finish(&mut self, token: OAuthToken, cx: &mut Context<Self>) {
        let credentials = self.credentials.clone();
        let host = self.host_base.clone();
        let on_signed_in = self.on_signed_in.clone();
        let workspace = self.workspace.clone();
        let access_token = token.access_token;
        self.persist_task = Some(cx.spawn(async move |this, cx| {
            let result = write_token(credentials, &host, &access_token, cx).await;
            let _ = this.update(cx, |_, cx| match result {
                Ok(()) => {
                    let auth = AuthToken::Bearer(access_token);
                    let _ = workspace.update(cx, |_, cx| (on_signed_in)(auth, cx));
                    cx.emit(DismissEvent);
                }
                Err(err) => {
                    log::error!("persisting GitHub token failed: {err:#}");
                    cx.notify();
                }
            });
        }));
    }

    fn cancel(&mut self, _: &menu::Cancel, _: &mut Window, cx: &mut Context<Self>) {
        cx.emit(DismissEvent);
    }
}

impl EventEmitter<DismissEvent> for SignInModal {}

impl Focusable for SignInModal {
    fn focus_handle(&self, _cx: &App) -> FocusHandle {
        self.focus_handle.clone()
    }
}

impl ModalView for SignInModal {}

impl Render for SignInModal {
    fn render(&mut self, _window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let body = match &self.state {
            ModalState::AwaitingCode => v_flex()
                .gap_2()
                .child(Label::new("Requesting a device code from GitHub…").size(LabelSize::Small))
                .into_any_element(),
            ModalState::Polling {
                user_code,
                verification_uri,
                ..
            } => {
                let user_code = user_code.clone();
                let url = verification_uri.clone();
                let url_str = url.to_string();
                v_flex()
                    .gap_2()
                    .child(Label::new("1. Open the verification page:").size(LabelSize::Small))
                    .child(
                        Button::new("pr-panel-open-url", url_str.clone())
                            .style(ButtonStyle::Outlined)
                            .on_click(move |_, _, cx| cx.open_url(&url_str)),
                    )
                    .child(Label::new("2. Enter this code:").size(LabelSize::Small))
                    .child(
                        Label::new(user_code)
                            .size(LabelSize::Large)
                            .color(Color::Accent),
                    )
                    .child(
                        Label::new("Waiting for authorization… this can take a moment.")
                            .size(LabelSize::XSmall)
                            .color(Color::Muted),
                    )
                    .into_any_element()
            }
            ModalState::Done => v_flex()
                .gap_2()
                .child(Label::new("Signed in. Persisting token…").size(LabelSize::Small))
                .into_any_element(),
            ModalState::Failed(err) => v_flex()
                .gap_2()
                .child(
                    Label::new(err.clone())
                        .size(LabelSize::Small)
                        .color(Color::Error),
                )
                .into_any_element(),
        };

        v_flex()
            .key_context("PrSignInModal")
            .track_focus(&self.focus_handle)
            .on_action(cx.listener(Self::cancel))
            .gap_3()
            .p_5()
            .min_w(rems(28.0))
            .bg(cx.theme().colors().elevated_surface_background)
            .rounded_md()
            .child(
                Label::new("Sign in to GitHub")
                    .size(LabelSize::Default),
            )
            .child(body)
            .child(
                v_flex()
                    .gap_2()
                    .child(
                        Label::new("Or paste a personal access token (classic, with `repo` scope)")
                            .size(LabelSize::XSmall)
                            .color(Color::Muted),
                    )
                    .child(
                        div()
                            .border_1()
                            .border_color(cx.theme().colors().border)
                            .rounded_md()
                            .child(self.pat_editor.clone()),
                    )
                    .child(
                        Button::new("pr-panel-use-pat", "Use this token")
                            .style(ButtonStyle::Filled)
                            .on_click(cx.listener(Self::use_pat)),
                    ),
            )
    }
}

/// Resolve the OAuth client id from settings or build env. Returns `None`
/// when the user hasn't configured one.
pub fn resolve_client_id(setting: Option<&str>) -> Option<String> {
    if let Some(id) = setting.filter(|s| !s.is_empty()) {
        return Some(id.to_string());
    }
    compiled_client_id().map(|s| s.to_string())
}

/// Suppress unused imports we keep around for upcoming features.
#[allow(dead_code)]
fn _keep_username_alias() -> &'static str {
    credentials_username()
}
