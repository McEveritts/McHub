//! Admin Operations → Updates tab: release status, channel management, apply/rollback flow,
//! restart-surviving polling, build metadata, plain-text release notes, and operation logs.

use gloo_timers::future::TimeoutFuture;
use leptos::prelude::*;
use mchub_models::{
    ApiErrorResponse, ApplyUpdateRequest, RollbackUpdateRequest, SetUpdateChannelRequest,
    UpdateChannel, UpdateMode, UpdateOperationAccepted, UpdateOperationAction,
    UpdateOperationState, UpdateOperationSummary, UpdateReadinessResponse, UpdateReadinessStatus,
    UpdateSignatureStatus, UpdateStatusResponse,
};
use wasm_bindgen::JsCast;
use wasm_bindgen_futures::{spawn_local, JsFuture};
use web_sys::{Headers, Request, RequestCache, RequestCredentials, RequestInit, Response};

use crate::api::{
    api_get, api_post, api_post_empty, api_put, copy_to_clipboard, encode_uri_component,
    fmt_date_time, fmt_relative_time, focus_by_id, ApiErr,
};
use crate::components::{Callout, Chip, Dot};
use crate::icons::{Icon, IconName};
use crate::{read_storage, remove_storage, save_storage, AppContext};

const ACTIVE_OP_STORAGE_KEY: &str = "mchub-active-update-op";
const ADOPT_COMMAND: &str = "sudo /opt/mchub/mchub-server release adopt";
const POLL_INTERVAL_MS: u32 = 2_000;
const POLL_TIMEOUT_MS: f64 = 900_000.0;
const IDLE_GRACE_MS: f64 = 10_000.0;
const MISSING_OP_GRACE_MS: f64 = 15_000.0;
const RESTARTING_LABEL: &str = "Server restarting — waiting for readiness…";

fn prefix_chars(raw: &str, max_chars: usize) -> &str {
    let trimmed = raw.trim();
    match trimmed.char_indices().nth(max_chars) {
        Some((idx, _)) => &trimmed[..idx],
        None => trimmed,
    }
}

fn short_sha(raw: &str) -> &str {
    prefix_chars(raw, 7)
}

fn short_id(raw: &str) -> &str {
    prefix_chars(raw, 8)
}

fn safe_github_url(raw: &str) -> Option<String> {
    let trimmed = raw.trim();
    trimmed
        .starts_with("https://github.com/")
        .then(|| trimmed.to_string())
}

fn safe_https_url(raw: &str) -> Option<String> {
    let trimmed = raw.trim();
    trimmed.starts_with("https://").then(|| trimmed.to_string())
}

fn is_restart_status(status: u16) -> bool {
    status == 0 || matches!(status, 502..=504)
}

/// Distinguishes transport/reverse-proxy gateway drops from structured JSON `ApiError`
/// responses emitted by a live McHub process (e.g. Jellyfin unreachable -> `bad_gateway`).
fn is_proxy_restart_err(err: &crate::api::ApiErr) -> bool {
    err.status == 0 || matches!(err.code.as_str(), "http_502" | "http_503" | "http_504")
}

fn is_inline_step_up_err(err: &crate::api::ApiErr) -> bool {
    matches!(
        err.code.as_str(),
        "step_up_required"
            | "step_up_invalid"
            | "step_up_failed"
            | "step_up_unavailable"
            | "too_many_requests"
    )
}

fn focus_deferred(element_id: &'static str) {
    spawn_local(async move {
        TimeoutFuture::new(0).await;
        focus_by_id(element_id);
    });
}

fn release_supports_in_app_update(st: &UpdateStatusResponse) -> bool {
    let sig_ok = !st
        .available
        .as_ref()
        .is_some_and(|avail| avail.signature_status.blocks_apply());
    if !sig_ok {
        return false;
    }
    st.mode != UpdateMode::Systemd
        || st
            .available
            .as_ref()
            .is_some_and(|avail| avail.updater_protocol.unwrap_or(0) >= 1)
}

fn sig_status_badge(status: UpdateSignatureStatus) -> (&'static str, &'static str) {
    let tone = match status {
        UpdateSignatureStatus::Verified => "ok",
        UpdateSignatureStatus::LegacyUnsigned
        | UpdateSignatureStatus::CustomRepoUnsigned
        | UpdateSignatureStatus::Disabled => "warn",
        UpdateSignatureStatus::Missing | UpdateSignatureStatus::Invalid => "bad",
        UpdateSignatureStatus::Unknown => "idle",
    };
    (tone, status.label())
}

fn readiness_tone(status: UpdateReadinessStatus) -> &'static str {
    match status {
        UpdateReadinessStatus::Pass => "ok",
        UpdateReadinessStatus::Warn => "warn",
        UpdateReadinessStatus::Fail => "bad",
    }
}

fn readiness_overall_label(status: UpdateReadinessStatus) -> &'static str {
    match status {
        UpdateReadinessStatus::Pass => "Ready",
        UpdateReadinessStatus::Warn => "Review",
        UpdateReadinessStatus::Fail => "Action needed",
    }
}

fn is_legacy_rollback_blocked(st: &UpdateStatusResponse) -> bool {
    st.mode == UpdateMode::Systemd
        && st
            .previous
            .as_ref()
            .is_some_and(|prev| prev.updater_protocol.unwrap_or(0) < 1)
        && !st.recovery_required
}

fn format_bytes(bytes: u64) -> String {
    if bytes >= 1_048_576 {
        format!("{:.1} MB", bytes as f64 / 1_048_576.0)
    } else {
        format!("{} KB", (bytes / 1024).max(1))
    }
}

fn format_version_label(tag: &str, git_sha: &str) -> String {
    let sha = short_sha(git_sha);
    if sha.is_empty() || sha == "unknown" {
        tag.to_string()
    } else {
        format!("{tag} ({sha})")
    }
}

fn format_built_arch(arch: &str, built_at: &str) -> String {
    let trimmed_date = built_at.trim();
    if trimmed_date.is_empty() {
        return arch.to_string();
    }
    let formatted = fmt_date_time(trimmed_date);
    if formatted == "—" {
        format!("{arch} · {trimmed_date}")
    } else {
        format!("{arch} · {formatted}")
    }
}

fn op_state_tone(state: UpdateOperationState) -> &'static str {
    match state {
        UpdateOperationState::Succeeded => "ok",
        UpdateOperationState::RolledBack | UpdateOperationState::RollingBack => "warn",
        UpdateOperationState::Rejected
        | UpdateOperationState::FailedPreflight
        | UpdateOperationState::Failed
        | UpdateOperationState::RecoveryRequired => "bad",
        s if s.is_active() => "accent",
        _ => "idle",
    }
}

fn op_version_transition(op: &UpdateOperationSummary) -> String {
    match op.to_version.as_deref().filter(|s| !s.trim().is_empty()) {
        Some(to) => format!("{} → {to}", op.from_version),
        None => op.from_version.clone(),
    }
}

fn sync_update_badge(ctx: AppContext, status: &UpdateStatusResponse) {
    let tag = if status.mode != UpdateMode::Demo && status.update_available {
        status.available.as_ref().map(|r| r.tag.clone())
    } else {
        None
    };
    let _ = ctx.update_available_tag.try_set(tag);
}

fn trigger_page_reload() {
    if let Some(window) = web_sys::window() {
        let _ = window.location().reload();
    }
}

fn net_err(msg: impl Into<String>) -> ApiErr {
    ApiErr {
        status: 0,
        code: "network_error".to_string(),
        message: msg.into(),
    }
}

async fn probe_ready() -> Result<(), u16> {
    let window = web_sys::window().ok_or(0u16)?;
    let init = RequestInit::new();
    init.set_method("GET");
    init.set_credentials(RequestCredentials::Include);
    init.set_cache(RequestCache::NoStore);

    let request = Request::new_with_str_and_init("/api/hub/ready", &init).map_err(|_| 0u16)?;
    let resp_val = JsFuture::from(window.fetch_with_request(&request))
        .await
        .map_err(|_| 0u16)?;
    let resp: Response = resp_val.dyn_into().map_err(|_| 0u16)?;
    if resp.ok() {
        Ok(())
    } else {
        Err(resp.status())
    }
}

async fn fetch_operation_log(op_id: &str) -> Result<String, ApiErr> {
    let window = web_sys::window().ok_or_else(|| net_err("Browser window unavailable"))?;
    let path = format!(
        "/api/hub/admin/updates/operations/{}/log",
        encode_uri_component(op_id)
    );

    let init = RequestInit::new();
    init.set_method("GET");
    init.set_credentials(RequestCredentials::Include);
    init.set_cache(RequestCache::NoStore);

    let headers = Headers::new().map_err(|_| net_err("Failed to create request headers"))?;
    let _ = headers.set("Accept", "text/plain");
    init.set_headers(&headers);

    let request = Request::new_with_str_and_init(&path, &init)
        .map_err(|_| net_err("Failed to build log request"))?;
    let resp_val = JsFuture::from(window.fetch_with_request(&request))
        .await
        .map_err(|_| net_err("Network request failed. Check your connection."))?;
    let resp: Response = resp_val
        .dyn_into()
        .map_err(|_| net_err("Invalid HTTP response object"))?;

    let status = resp.status();
    let text_promise = resp
        .text()
        .map_err(|_| net_err("Failed to read response body"))?;
    let text_val = JsFuture::from(text_promise)
        .await
        .map_err(|_| net_err("Failed to decode response body"))?;
    let text = text_val.as_string().unwrap_or_default();

    if !resp.ok() {
        let err = if let Ok(parsed) = serde_json::from_str::<ApiErrorResponse>(&text) {
            ApiErr {
                status,
                code: parsed.code,
                message: parsed.error,
            }
        } else {
            let trimmed = text.trim();
            let message = if !trimmed.is_empty()
                && !trimmed.starts_with('<')
                && !trimmed.starts_with('{')
                && !trimmed.starts_with('[')
                && trimmed.len() <= 240
            {
                trimmed.to_string()
            } else {
                format!("Could not load operation log ({status}).")
            };
            ApiErr {
                status,
                code: format!("http_{status}"),
                message,
            }
        };
        return Err(err);
    }

    Ok(text)
}

fn synthetic_accepted_op(
    accepted: &UpdateOperationAccepted,
    channel: UpdateChannel,
    from_version: String,
    to_version: Option<String>,
    signature_status: Option<UpdateSignatureStatus>,
    signature_key_id: Option<String>,
) -> UpdateOperationSummary {
    UpdateOperationSummary {
        id: accepted.operation_id.clone(),
        action: accepted.action,
        state: accepted.state,
        channel: Some(channel),
        from_version,
        to_version,
        started_at: String::new(),
        updated_at: String::new(),
        completed_at: None,
        exit_code: None,
        error: None,
        snapshot_path: None,
        snapshot_schema_version: None,
        has_log: false,
        signature_status,
        signature_key_id,
    }
}

fn render_copyable_command(
    key: &'static str,
    command: String,
    aria_label: &'static str,
    copied_key: RwSignal<Option<String>>,
    on_copy: Callback<(&'static str, String)>,
) -> impl IntoView {
    let cmd_for_click = command.clone();
    view! {
        <div class="mh-upd-cmd">
            <code class="mh-ops-path mh-upd-cmd-code">{command}</code>
            <button
                type="button"
                class="af-v2-btn af-v2-btn--sm mh-upd-copy-btn"
                aria-label=aria_label
                on:click=move |_| on_copy.run((key, cmd_for_click.clone()))
            >
                {move || {
                    if copied_key.with(|k| k.as_deref() == Some(key)) {
                        view! {
                            <Icon name=IconName::Check class="af-icon--sm" />
                            <span>"Copied"</span>
                        }
                        .into_any()
                    } else {
                        view! {
                            <Icon name=IconName::Copy class="af-icon--sm" />
                            <span>"Copy"</span>
                        }
                        .into_any()
                    }
                }}
            </button>
        </div>
    }
}

#[allow(clippy::too_many_lines)]
fn render_mode_callout(
    st: &UpdateStatusResponse,
    copied_key: RwSignal<Option<String>>,
    on_copy: Callback<(&'static str, String)>,
) -> Option<AnyView> {
    if st.recovery_required {
        return Some(
            view! {
                <Callout
                    tone="bad"
                    title="Recovery required"
                    body="The previous cutover did not complete cleanly. Use Roll back below \
                          (or run mchub-server release rollback as root) before starting \
                          another update."
                />
            }
            .into_any(),
        );
    }
    match st.mode {
        UpdateMode::Systemd if st.layout_ok && st.capabilities.can_apply => None,
        UpdateMode::Systemd => {
            let body = st
                .disabled_reason
                .as_ref()
                .map(|r| r.message.clone())
                .unwrap_or_else(|| {
                    "Adopt the versioned release layout on the server host to enable in-app \
                     upgrades and rollbacks."
                        .to_string()
                });
            Some(
                view! {
                    <Callout tone="warn" title="Host updater not initialized" body=body>
                        {render_copyable_command(
                            "adopt",
                            ADOPT_COMMAND.to_string(),
                            "Copy host release adopt command",
                            copied_key,
                            on_copy,
                        )}
                    </Callout>
                }
                .into_any(),
            )
        }
        UpdateMode::Container => {
            let pull_cmd = st
                .available
                .as_ref()
                .and_then(|r| r.pull_command.clone())
                .or_else(|| st.pull_command.clone())
                .filter(|s| !s.trim().is_empty());
            if let Some(hook) = st.container_hook.as_ref() {
                let body = format!(
                    "Connected to {} ({}). Install asks your container orchestrator to pull the \
                     new image and restart McHub. Manual pull commands remain below.",
                    hook.kind.label(),
                    hook.target_host
                );
                return Some(match pull_cmd {
                    Some(cmd) => view! {
                        <Callout
                            tone="ok"
                            title="Container update hook connected"
                            body=body
                        >
                            {render_copyable_command(
                                "pull",
                                cmd,
                                "Copy container image pull command",
                                copied_key,
                                on_copy,
                            )}
                        </Callout>
                    }
                    .into_any(),
                    None => view! {
                        <Callout
                            tone="ok"
                            title="Container update hook connected"
                            body=body
                        />
                    }
                    .into_any(),
                });
            }
            Some(match pull_cmd {
                Some(cmd) => view! {
                    <Callout
                        tone="accent"
                        title="Container deployment — update via image pull"
                        body="McHub runs inside an immutable container image and cannot replace \
                              itself in place. Pull the tag below and recreate the container \
                              (or automate with Watchtower/Diun)."
                    >
                        {render_copyable_command(
                            "pull",
                            cmd,
                            "Copy container image pull command",
                            copied_key,
                            on_copy,
                        )}
                    </Callout>
                }
                .into_any(),
                None => view! {
                    <Callout
                        tone="accent"
                        title="Container deployment — update via image pull"
                        body="McHub runs inside an immutable container image and cannot replace \
                              itself in place. Pull the latest image tag and recreate the \
                              container (or automate with Watchtower/Diun)."
                    />
                }
                .into_any(),
            })
        }
        UpdateMode::Managed => {
            let body = st
                .disabled_reason
                .as_ref()
                .map(|r| r.message.clone())
                .unwrap_or_else(|| {
                    "Updates for this instance are handled by AetherFlow Marketplace. Apply \
                     releases from your marketplace dashboard."
                        .to_string()
                });
            Some(
                view! {
                    <Callout
                        tone="accent"
                        title="Managed by AetherFlow Marketplace"
                        body=body
                    />
                }
                .into_any(),
            )
        }
        UpdateMode::Notify => {
            let body = st
                .disabled_reason
                .as_ref()
                .map(|r| r.message.clone())
                .unwrap_or_else(|| {
                    "Release checks are active, but in-app binary replacement is disabled on \
                     this host."
                        .to_string()
                });
            let dl_url = st
                .available
                .as_ref()
                .and_then(|r| safe_https_url(&r.download_url));
            let asset_label = st.available.as_ref().map(|r| match r.asset_size {
                Some(sz) if sz > 0 => {
                    format!("Download {} ({})", r.asset_name, format_bytes(sz))
                }
                _ => format!("Download {}", r.asset_name),
            });
            let sha_snippet = st.available.as_ref().and_then(|r| {
                r.asset_sha256
                    .as_deref()
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    .map(|sha| format!("{sha}  {}", r.asset_name))
            });
            if dl_url.is_some() || sha_snippet.is_some() {
                Some(
                    view! {
                        <Callout tone="accent" title="Notify-only mode" body=body>
                            <div class="mh-upd-notify-extras">
                                {dl_url.zip(asset_label).map(|(href, label)| {
                                    view! {
                                        <a
                                            class="af-v2-btn af-v2-btn--sm"
                                            href=href
                                            target="_blank"
                                            rel="noopener noreferrer"
                                        >
                                            <Icon name=IconName::Download class="af-icon--sm" />
                                            <span>{label}</span>
                                        </a>
                                    }
                                })}
                                {sha_snippet.map(|snippet| {
                                    render_copyable_command(
                                        "sha",
                                        snippet,
                                        "Copy SHA-256 checksum line",
                                        copied_key,
                                        on_copy,
                                    )
                                })}
                            </div>
                        </Callout>
                    }
                    .into_any(),
                )
            } else {
                Some(
                    view! {
                        <Callout tone="accent" title="Notify-only mode" body=body />
                    }
                    .into_any(),
                )
            }
        }
        UpdateMode::Off => {
            let body = st
                .disabled_reason
                .as_ref()
                .map(|r| r.message.clone())
                .unwrap_or_else(|| {
                    "Outbound release checks and in-app upgrades are turned off in the server \
                     configuration."
                        .to_string()
                });
            Some(
                view! {
                    <Callout tone="warn" title="Update checks disabled" body=body />
                }
                .into_any(),
            )
        }
        UpdateMode::Demo => Some(
            view! {
                <Callout
                    tone="accent"
                    title="Demo preview — updater disabled"
                    body="Outbound GitHub release checks, channel switches, and host upgrades \
                          are disabled in demo mode."
                />
            }
            .into_any(),
        ),
    }
}

struct PasswordFieldProps {
    input_id: &'static str,
    error_id: &'static str,
    password: RwSignal<String>,
    error: RwSignal<Option<String>>,
    disabled: RwSignal<bool>,
    on_submit: Callback<()>,
}

fn render_password_confirm_field(props: PasswordFieldProps) -> impl IntoView {
    let PasswordFieldProps {
        input_id,
        error_id,
        password,
        error,
        disabled,
        on_submit,
    } = props;
    view! {
        <div class="af-v2-field mh-upd-pw-field">
            <label class="af-v2-label" for=input_id>
                "Confirm media account password"
            </label>
            <input
                id=input_id
                type="password"
                class="af-v2-input"
                class:mh-input--invalid=move || error.with(Option::is_some)
                autocomplete="current-password"
                autocapitalize="none"
                spellcheck="false"
                maxlength="512"
                placeholder="Enter your password"
                aria-invalid=move || error.with(|e| e.is_some().then_some("true"))
                aria-describedby=move || error.with(|e| e.as_ref().map(|_| error_id))
                disabled=move || disabled.get()
                prop:value=move || password.get()
                on:input=move |ev| {
                    let _ = password.try_set(event_target_value(&ev));
                    let _ = error.try_set(None);
                }
                on:keydown=move |ev: leptos::ev::KeyboardEvent| {
                    if ev.key() == "Enter" && !ev.is_composing() {
                        ev.prevent_default();
                        if !disabled.try_get_untracked().unwrap_or(true)
                            && !password.try_with_untracked(String::is_empty).unwrap_or(true)
                        {
                            let _ = on_submit.try_run(());
                        }
                    }
                }
            />
            {move || {
                error.get().map(|msg| {
                    view! {
                        <p id=error_id class="af-v2-hint mh-field-error" role="alert">
                            {msg}
                        </p>
                    }
                })
            }}
        </div>
    }
}

struct RollbackConfirmProps {
    confirm_tag: String,
    snapshot_avail: bool,
    restore_snapshot: RwSignal<bool>,
    confirm_rollback: RwSignal<bool>,
    rollback_password: Option<RwSignal<String>>,
    rollback_pw_error: RwSignal<Option<String>>,
    submitting_action: RwSignal<bool>,
    on_submit: Callback<()>,
}

fn render_rollback_confirm(props: RollbackConfirmProps) -> impl IntoView {
    let RollbackConfirmProps {
        confirm_tag,
        snapshot_avail,
        restore_snapshot,
        confirm_rollback,
        rollback_password,
        rollback_pw_error,
        submitting_action,
        on_submit,
    } = props;
    let prompt = format!(
        "Roll back to {confirm_tag}? McHub will switch to the previous release slot and briefly \
         restart."
    );
    view! {
        <div class="mh-admin-chan-confirm mh-upd-rollback-confirm">
            <div class="mh-admin-chan-confirm-copy mh-upd-confirm-stack">
                <span>{prompt}</span>
                {snapshot_avail.then(|| {
                    view! {
                        <label class="mh-upd-checkbox">
                            <input
                                type="checkbox"
                                prop:checked=move || restore_snapshot.get()
                                on:change=move |ev| {
                                    let checked = ev
                                        .target()
                                        .and_then(|t| {
                                            t.dyn_into::<web_sys::HtmlInputElement>().ok()
                                        })
                                        .map(|input| input.checked());
                                    if let Some(val) = checked {
                                        restore_snapshot.set(val);
                                    }
                                }
                            />
                            <span>"Also restore pre-update database snapshot"</span>
                        </label>
                    }
                })}
            </div>
            {rollback_password.map(|pw| {
                render_password_confirm_field(PasswordFieldProps {
                    input_id: "upd-rollback-password",
                    error_id: "upd-rollback-password-err",
                    password: pw,
                    error: rollback_pw_error,
                    disabled: submitting_action,
                    on_submit,
                })
            })}
            <div class="mh-admin-chan-confirm-btns">
                <button
                    type="button"
                    class="af-v2-btn af-v2-btn--sm"
                    data-variant="ghost"
                    disabled=move || submitting_action.get()
                    on:click=move |_| {
                        confirm_rollback.set(false);
                        rollback_pw_error.set(None);
                        if let Some(pw) = rollback_password {
                            pw.set(String::new());
                        }
                        focus_by_id("upd-rollback-btn");
                    }
                >
                    "Cancel"
                </button>
                <button
                    type="button"
                    class="af-v2-btn af-v2-btn--sm"
                    data-tone="warn"
                    disabled=move || {
                        submitting_action.get()
                            || rollback_password.is_some_and(|pw| pw.with(String::is_empty))
                    }
                    on:click=move |_| on_submit.run(())
                >
                    <span>
                        {move || {
                            if submitting_action.get() {
                                "Starting…"
                            } else {
                                "Confirm rollback"
                            }
                        }}
                    </span>
                </button>
            </div>
        </div>
    }
}

fn render_receipt_row(
    op: UpdateOperationSummary,
    open_log_id: RwSignal<Option<String>>,
    log_loading: RwSignal<bool>,
    log_text: RwSignal<Option<String>>,
    log_error: RwSignal<Option<String>>,
    toggle_log: Callback<String>,
) -> impl IntoView {
    let tone = op_state_tone(op.state);
    let state_label = op.state.label();
    let action_label = op.action.label();
    let transition = op_version_transition(&op);
    let rel_time = fmt_relative_time(&op.started_at);
    let id_short = short_id(&op.id).to_string();
    let op_id_btn = op.id.clone();
    let op_id_aria = op.id.clone();
    let op_id_lbl = op.id.clone();
    let op_id_panel = op.id.clone();
    let has_log = op.has_log;
    let err_note = op.error.filter(|e| !e.trim().is_empty());
    let sig_badge = op
        .signature_status
        .filter(|s| *s != UpdateSignatureStatus::Unknown)
        .map(sig_status_badge);

    view! {
        <div class="mh-audit-row">
            <div class="mh-audit-head mh-upd-receipt-head">
                <div class="mh-upd-receipt-lead">
                    <Chip tone=tone xs=true>{state_label}</Chip>
                    <span class="mh-upd-receipt-action">{action_label}</span>
                    <code class="mh-upd-mono">{transition}</code>
                    {sig_badge.map(|(sig_tone, sig_label)| {
                        view! { <Chip tone=sig_tone xs=true>{sig_label}</Chip> }
                    })}
                </div>
                <div class="mh-upd-receipt-meta">
                    <span class="mh-muted">{rel_time}</span>
                    <code class="mh-upd-op-id">{id_short}</code>
                    {has_log.then(|| {
                        view! {
                            <button
                                type="button"
                                class="af-v2-btn af-v2-btn--xs"
                                data-variant="ghost"
                                aria-expanded=move || {
                                    open_log_id
                                        .with(|cur| cur.as_deref() == Some(op_id_aria.as_str()))
                                        .to_string()
                                }
                                on:click=move |_| toggle_log.run(op_id_btn.clone())
                            >
                                {move || {
                                    let is_open = open_log_id
                                        .with(|cur| cur.as_deref() == Some(op_id_lbl.as_str()));
                                    if is_open { "Hide log" } else { "View log" }
                                }}
                            </button>
                        }
                    })}
                </div>
            </div>
            {err_note.map(|msg| {
                view! { <div class="mh-ops-subtext mh-upd-receipt-err">{msg}</div> }
            })}
            {has_log.then(|| {
                view! {
                    {move || {
                        let is_open = open_log_id
                            .with(|cur| cur.as_deref() == Some(op_id_panel.as_str()));
                        is_open.then(|| {
                            if log_loading.get() {
                                view! {
                                    <p class="af-v2-hint">"Loading operation log…"</p>
                                }
                                .into_any()
                            } else if let Some(err) = log_error.get() {
                                view! {
                                    <p class="mh-ops-subtext mh-upd-receipt-err">{err}</p>
                                }
                                .into_any()
                            } else {
                                let text = log_text
                                    .get()
                                    .filter(|t| !t.is_empty())
                                    .unwrap_or_else(|| "(Log output is empty.)".to_string());
                                view! {
                                    <pre
                                        class="mh-upd-log"
                                        tabindex="0"
                                        role="region"
                                        aria-label="Operation log"
                                    >
                                        {text}
                                    </pre>
                                }
                                .into_any()
                            }
                        })
                    }}
                }
            })}
        </div>
    }
}

#[component]
pub fn AdminUpdatesPanel(
    active: Signal<bool>,
    #[prop(optional)] dismiss_subconfirm: Option<RwSignal<Option<Callback<()>>>>,
) -> impl IntoView {
    let ctx = crate::app();

    let status_data = RwSignal::new(None::<UpdateStatusResponse>);
    let readiness_data = RwSignal::new(None::<UpdateReadinessResponse>);
    let readiness_loading = RwSignal::new(false);
    let readiness_error = RwSignal::new(None::<String>);
    let initial_loading = RwSignal::new(true);
    let checking = RwSignal::new(false);
    let saving_channel = RwSignal::new(false);
    let submitting_action = RwSignal::new(false);

    let draft_channel = RwSignal::new(UpdateChannel::Stable);
    let draft_dirty = RwSignal::new(false);

    let confirm_install = RwSignal::new(false);
    let confirm_rollback = RwSignal::new(false);
    let restore_snapshot = RwSignal::new(false);
    let install_password = RwSignal::new(String::new());
    let rollback_password = RwSignal::new(String::new());
    let install_pw_error = RwSignal::new(None::<String>);
    let rollback_pw_error = RwSignal::new(None::<String>);

    let action_error = RwSignal::new(None::<String>);
    let poll_notice = RwSignal::new(None::<String>);
    let poll_timed_out = RwSignal::new(None::<String>);

    let initial_stored_op = read_storage(ACTIVE_OP_STORAGE_KEY).filter(|s| !s.trim().is_empty());
    let tracked_op_id = RwSignal::new(initial_stored_op);
    let tracked_op = RwSignal::new(None::<UpdateOperationSummary>);
    let just_started_op = RwSignal::new(false);
    let poll_gen = RwSignal::new(0u64);

    let baseline_build = RwSignal::new(None::<(String, String)>);

    let copied_key = RwSignal::new(None::<String>);
    let copy_seq = RwSignal::new(0u64);

    let open_log_id = RwSignal::new(None::<String>);
    let log_seq = RwSignal::new(0u64);
    let log_loading = RwSignal::new(false);
    let log_text = RwSignal::new(None::<String>);
    let log_error = RwSignal::new(None::<String>);

    on_cleanup(move || {
        let _ = poll_gen.try_update(|g| *g = g.wrapping_add(1));
        let _ = install_password.try_set(String::new());
        let _ = rollback_password.try_set(String::new());
        let _ = install_pw_error.try_set(None);
        let _ = rollback_pw_error.try_set(None);
        if let Some(slot) = dismiss_subconfirm {
            let _ = slot.try_set(None);
        }
    });

    if let Some(slot) = dismiss_subconfirm {
        Effect::new(move |_| {
            let inst = confirm_install.get();
            let roll = confirm_rollback.get();
            if inst || roll {
                let target_id = if inst {
                    "upd-install-btn"
                } else {
                    "upd-rollback-btn"
                };
                let cb = Callback::new(move |()| {
                    if submitting_action.try_get_untracked().unwrap_or(false) {
                        return;
                    }
                    let _ = confirm_install.try_set(false);
                    let _ = confirm_rollback.try_set(false);
                    let _ = install_password.try_set(String::new());
                    let _ = rollback_password.try_set(String::new());
                    let _ = install_pw_error.try_set(None);
                    let _ = rollback_pw_error.try_set(None);
                    focus_by_id(target_id);
                });
                let _ = slot.try_set(Some(cb));
            } else {
                let _ = slot.try_set(None);
            }
        });
    }

    let apply_status = move |resp: UpdateStatusResponse| {
        if baseline_build.try_get_untracked().flatten().is_none() {
            let _ = baseline_build.try_set(Some((
                resp.current.version.clone(),
                resp.current.build_id.clone(),
            )));
        }
        if !draft_dirty.try_get_untracked().unwrap_or(false) {
            let _ = draft_channel.try_set(resp.channel);
        }
        sync_update_badge(ctx, &resp);
        if status_data
            .try_with_untracked(|cur| cur.as_ref() == Some(&resp))
            .unwrap_or(false)
        {
            return;
        }
        let _ = status_data.try_set(Some(resp));
    };

    let build_changed_from_baseline = move |st: &UpdateStatusResponse| -> Option<String> {
        let base = baseline_build.try_get_untracked().flatten();
        let changed = match base {
            Some((bv, bb)) => {
                (!st.current.build_id.is_empty() && st.current.build_id != bb)
                    || (!st.current.version.is_empty() && st.current.version != bv)
            }
            None => {
                !crate::WEB_BUILD_ID.is_empty()
                    && !st.current.build_id.is_empty()
                    && st.current.build_id != crate::WEB_BUILD_ID
            }
        };
        changed.then(|| st.current.version.clone())
    };

    let notify_reload_available = move |tone: &'static str, ver: String, verb: &'static str| {
        let clean = ver
            .trim()
            .strip_prefix('v')
            .unwrap_or(ver.trim())
            .to_string();
        let _ = ctx.server_update_dismissed.try_set(false);
        let _ = ctx.server_updated_version.try_set(Some(clean.clone()));
        ctx.show_toast_with_action(
            tone,
            format!("McHub {verb} to v{clean}."),
            "Reload now",
            Callback::new(|()| trigger_page_reload()),
            15_000,
        );
    };

    let finish_terminal_op =
        move |op: &UpdateOperationSummary, fresh_status: Option<&UpdateStatusResponse>| {
            remove_storage(ACTIVE_OP_STORAGE_KEY);
            let _ = tracked_op_id.try_set(None);
            let _ = tracked_op.try_set(Some(op.clone()));
            let _ = just_started_op.try_set(false);
            let _ = poll_notice.try_set(None);
            let _ = poll_timed_out.try_set(None);
            ctx.check_server_build_skew();

            let reload_ver = fresh_status.and_then(build_changed_from_baseline);
            match op.state {
                UpdateOperationState::Succeeded => {
                    if let Some(ver) = reload_ver {
                        let verb = match op.action {
                            UpdateOperationAction::Apply => "updated",
                            UpdateOperationAction::Rollback => "rolled back",
                        };
                        notify_reload_available("ok", ver, verb);
                    } else {
                        let msg = match op.action {
                            UpdateOperationAction::Apply => "Update completed.",
                            UpdateOperationAction::Rollback => "Rollback completed.",
                        };
                        ctx.show_toast("ok", msg);
                    }
                }
                UpdateOperationState::RolledBack => {
                    if let Some(ver) = reload_ver {
                        notify_reload_available("warn", ver, "rolled back");
                    } else {
                        ctx.show_toast("warn", "Update rolled back to the previous release slot.");
                    }
                }
                UpdateOperationState::RecoveryRequired => {
                    ctx.show_toast("bad", "Update requires manual host recovery.");
                }
                _ => {
                    let msg = op.error.clone().unwrap_or_else(|| {
                        format!("Operation {}.", op.state.label().to_lowercase())
                    });
                    ctx.show_toast("bad", msg);
                }
            }
        };

    let start_polling = move |op_id_opt: Option<String>, started_now: bool| {
        let Some(gen) = poll_gen.try_update(|g| {
            *g = g.wrapping_add(1);
            *g
        }) else {
            return;
        };
        if let Some(id) = op_id_opt.as_ref().filter(|s| !s.trim().is_empty()) {
            save_storage(ACTIVE_OP_STORAGE_KEY, id);
            let _ = tracked_op_id.try_set(Some(id.clone()));
        }
        if started_now {
            let _ = just_started_op.try_set(true);
        }
        let _ = poll_timed_out.try_set(None);

        let started_ms = js_sys::Date::now();
        spawn_local(async move {
            let mut saw_restart = false;
            loop {
                TimeoutFuture::new(POLL_INTERVAL_MS).await;
                if poll_gen.try_get_untracked() != Some(gen) {
                    break;
                }
                let is_active = active.try_get_untracked().unwrap_or(false);
                let keep_going = is_active || just_started_op.try_get_untracked().unwrap_or(false);
                if !keep_going {
                    break;
                }
                let elapsed = js_sys::Date::now() - started_ms;
                if elapsed >= POLL_TIMEOUT_MS {
                    let _ = poll_notice.try_set(None);
                    let _ = just_started_op.try_set(false);
                    let _ = poll_timed_out.try_set(Some(
                        "Update status could not be confirmed within 15 minutes. Check the \
                         server status or click Check now to refresh."
                            .to_string(),
                    ));
                    break;
                }

                let ready_res = probe_ready().await;
                if poll_gen.try_get_untracked() != Some(gen) {
                    break;
                }
                if let Err(code) = ready_res {
                    if is_restart_status(code) {
                        saw_restart = true;
                        let _ = poll_notice.try_set(Some(RESTARTING_LABEL.to_string()));
                        continue;
                    }
                }

                let status_res = api_get::<UpdateStatusResponse>("/api/hub/admin/updates").await;
                if poll_gen.try_get_untracked() != Some(gen) {
                    break;
                }
                match status_res {
                    Err(err) if is_restart_status(err.status) => {
                        saw_restart = true;
                        let _ = poll_notice.try_set(Some(RESTARTING_LABEL.to_string()));
                        continue;
                    }
                    Err(err) => {
                        let _ = poll_notice.try_set(None);
                        let _ = just_started_op.try_set(false);
                        let _ = action_error.try_set(Some(err.message));
                        break;
                    }
                    Ok(resp) => {
                        let _ = poll_notice.try_set(None);
                        let wanted_id = op_id_opt
                            .clone()
                            .or_else(|| tracked_op_id.try_get_untracked().flatten());

                        let mut resolved = resp
                            .operation
                            .as_ref()
                            .filter(|o| {
                                o.state.is_active() || wanted_id.as_deref() == Some(o.id.as_str())
                            })
                            .cloned()
                            .or_else(|| {
                                wanted_id.as_deref().and_then(|id| {
                                    resp.recent_operations.iter().find(|o| o.id == id).cloned()
                                })
                            });

                        let mut op_not_found = false;
                        if resolved.is_none() {
                            if let Some(ref id) = wanted_id {
                                let url = format!(
                                    "/api/hub/admin/updates/operations/{}",
                                    encode_uri_component(id)
                                );
                                let op_res = api_get::<UpdateOperationSummary>(&url).await;
                                if poll_gen.try_get_untracked() != Some(gen) {
                                    break;
                                }
                                match op_res {
                                    Ok(summary) => resolved = Some(summary),
                                    Err(err) if is_restart_status(err.status) => {
                                        saw_restart = true;
                                        let _ =
                                            poll_notice.try_set(Some(RESTARTING_LABEL.to_string()));
                                        continue;
                                    }
                                    Err(err) if err.status == 404 => {
                                        op_not_found = true;
                                    }
                                    Err(_) => {}
                                }
                            }
                        }

                        if let Some(op) = resolved {
                            if op.state.is_active() {
                                save_storage(ACTIVE_OP_STORAGE_KEY, &op.id);
                                let _ = tracked_op_id.try_set(Some(op.id.clone()));
                                let _ = tracked_op.try_set(Some(op));
                                apply_status(resp);
                                continue;
                            }
                            if op.state.is_terminal() {
                                let snapshot = resp.clone();
                                apply_status(resp);
                                finish_terminal_op(&op, Some(&snapshot));
                                break;
                            }
                            apply_status(resp);
                            if !started_now || elapsed >= IDLE_GRACE_MS {
                                remove_storage(ACTIVE_OP_STORAGE_KEY);
                                let _ = tracked_op_id.try_set(None);
                                let _ = just_started_op.try_set(false);
                                break;
                            }
                        } else {
                            let snapshot = resp.clone();
                            apply_status(resp);
                            if let Some(ver) = build_changed_from_baseline(&snapshot) {
                                remove_storage(ACTIVE_OP_STORAGE_KEY);
                                let _ = tracked_op_id.try_set(None);
                                let _ = just_started_op.try_set(false);
                                ctx.check_server_build_skew();
                                notify_reload_available("ok", ver, "updated");
                                break;
                            }
                            if started_now && saw_restart {
                                if let Some(latest) = snapshot
                                    .recent_operations
                                    .first()
                                    .filter(|o| o.state.is_terminal())
                                {
                                    finish_terminal_op(latest, Some(&snapshot));
                                    break;
                                }
                            }
                            if op_not_found || !started_now || elapsed >= MISSING_OP_GRACE_MS {
                                remove_storage(ACTIVE_OP_STORAGE_KEY);
                                let _ = tracked_op_id.try_set(None);
                                let _ = just_started_op.try_set(false);
                                break;
                            }
                        }
                    }
                }
            }
        });
    };

    let load_status = move || {
        let had_data = status_data
            .try_with_untracked(Option::is_some)
            .unwrap_or(false);
        if !had_data {
            let _ = initial_loading.try_set(true);
        }
        spawn_local(async move {
            let res = api_get::<UpdateStatusResponse>("/api/hub/admin/updates").await;
            if poll_gen.try_get_untracked().is_none() {
                return;
            }
            match res {
                Ok(resp) => {
                    let _ = initial_loading.try_set(false);
                    let _ = action_error.try_set(None);
                    let active_op = resp
                        .operation
                        .as_ref()
                        .filter(|o| o.state.is_active())
                        .cloned();
                    let stored_id =
                        read_storage(ACTIVE_OP_STORAGE_KEY).filter(|s| !s.trim().is_empty());
                    let snapshot = resp.clone();
                    apply_status(resp);

                    if let Some(op) = active_op {
                        let op_id = op.id.clone();
                        let _ = tracked_op.try_set(Some(op));
                        start_polling(Some(op_id), false);
                    } else if let Some(sid) = stored_id {
                        let matching = snapshot
                            .operation
                            .as_ref()
                            .filter(|o| o.id == sid)
                            .or_else(|| snapshot.recent_operations.iter().find(|o| o.id == sid));
                        match matching {
                            Some(op) if op.state.is_terminal() => {
                                finish_terminal_op(op, Some(&snapshot));
                            }
                            Some(op) if op.state.is_active() => {
                                let _ = tracked_op.try_set(Some(op.clone()));
                                start_polling(Some(sid), false);
                            }
                            _ => {
                                start_polling(Some(sid), false);
                            }
                        }
                    }
                }
                Err(err) => {
                    let _ = initial_loading.try_set(false);
                    let stored_id =
                        read_storage(ACTIVE_OP_STORAGE_KEY).filter(|s| !s.trim().is_empty());
                    if is_restart_status(err.status) && stored_id.is_some() {
                        let _ = poll_notice.try_set(Some(RESTARTING_LABEL.to_string()));
                        start_polling(stored_id, false);
                    } else {
                        let _ = action_error.try_set(Some(err.message));
                    }
                }
            }
        });
    };

    let readiness_notice = RwSignal::new(String::new());

    let load_readiness = move || {
        if readiness_loading.try_get_untracked().unwrap_or(false) {
            return;
        }
        let _ = readiness_loading.try_set(true);
        let _ = readiness_error.try_set(None);
        spawn_local(async move {
            let res = api_get::<UpdateReadinessResponse>("/api/hub/admin/updates/readiness").await;
            if poll_gen.try_get_untracked().is_none() {
                return;
            }
            let _ = readiness_loading.try_set(false);
            match res {
                Ok(resp) => {
                    let overall = readiness_overall_label(resp.overall);
                    let _ = readiness_data.try_set(Some(resp));
                    let _ = readiness_notice.try_set(format!("Update readiness: {overall}."));
                }
                Err(err) => {
                    if err.status == 401 {
                        ctx.handle_session_expired();
                        return;
                    }
                    let _ = readiness_error.try_set(Some(err.message));
                    let _ = readiness_notice
                        .try_set("Could not run update readiness checks.".to_string());
                }
            }
        });
    };

    Effect::new(move |_| {
        if active.get() {
            load_status();
            load_readiness();
        } else {
            let _ = install_password.try_set(String::new());
            let _ = rollback_password.try_set(String::new());
        }
    });

    let is_op_active = Memo::new(move |_| {
        if poll_notice.with(Option::is_some) {
            return true;
        }
        let from_tracked = tracked_op.with(|o| o.as_ref().is_some_and(|op| op.state.is_active()));
        let from_status = status_data.with(|s| {
            s.as_ref()
                .and_then(|st| st.operation.as_ref())
                .is_some_and(|op| op.state.is_active())
        });
        from_tracked || from_status
    });

    let current_active_op = Memo::new(move |_| {
        if let Some(op) = tracked_op.get().filter(|o| o.state.is_active()) {
            return Some(op);
        }
        status_data
            .get()
            .and_then(|st| st.operation)
            .filter(|o| o.state.is_active())
    });

    let on_check_now = move |_| {
        let timed_out = poll_timed_out.with_untracked(Option::is_some);
        let can_check =
            status_data.with_untracked(|s| s.as_ref().is_some_and(|st| st.capabilities.can_check));
        if !timed_out
            && (checking.get_untracked()
                || submitting_action.get_untracked()
                || is_op_active.get_untracked()
                || !can_check)
        {
            return;
        }
        checking.set(true);
        action_error.set(None);
        poll_timed_out.set(None);
        spawn_local(async move {
            let res = api_post_empty::<UpdateStatusResponse>("/api/hub/admin/updates/check").await;
            let _ = checking.try_set(false);
            match res {
                Ok(resp) => {
                    if timed_out {
                        let active_op = resp
                            .operation
                            .as_ref()
                            .filter(|o| o.state.is_active())
                            .cloned();
                        if active_op.is_none() {
                            remove_storage(ACTIVE_OP_STORAGE_KEY);
                            let _ = tracked_op_id.try_set(None);
                        }
                        let _ = tracked_op.try_set(active_op);
                    }
                    let toast = if resp.update_available {
                        let msg = resp
                            .available
                            .as_ref()
                            .map(|r| format!("McHub {} is available.", r.tag))
                            .unwrap_or_else(|| "An update is available.".to_string());
                        ("accent", msg)
                    } else if resp.last_check.ok && resp.last_check.from_cache {
                        (
                            "ok",
                            "Showing cached check result (wait up to 60s to re-query GitHub)."
                                .to_string(),
                        )
                    } else if resp.last_check.ok {
                        ("ok", "McHub is up to date.".to_string())
                    } else {
                        ("warn", "Unable to check for updates.".to_string())
                    };
                    apply_status(resp);
                    load_readiness();
                    ctx.show_toast(toast.0, toast.1);
                }
                Err(err) => {
                    let _ = action_error.try_set(Some(err.message));
                }
            }
        });
    };

    let on_save_channel = move |_| {
        let Some(st) = status_data.get_untracked() else {
            return;
        };
        let target = draft_channel.get_untracked();
        if !st.capabilities.can_change_channel
            || saving_channel.get_untracked()
            || is_op_active.get_untracked()
            || target == st.channel
        {
            return;
        }
        saving_channel.set(true);
        action_error.set(None);
        confirm_install.set(false);
        install_password.set(String::new());
        let req = SetUpdateChannelRequest { channel: target };
        spawn_local(async move {
            match api_put::<SetUpdateChannelRequest, UpdateStatusResponse>(
                "/api/hub/admin/updates/channel",
                &req,
            )
            .await
            {
                Ok(resp) => {
                    let can_check = resp.capabilities.can_check;
                    let saved = resp.channel;
                    let _ = draft_dirty.try_set(false);
                    let _ = draft_channel.try_set(saved);
                    apply_status(resp);
                    load_readiness();

                    let mut rate_limited = false;
                    if can_check {
                        let _ = checking.try_set(true);
                        match api_post_empty::<UpdateStatusResponse>("/api/hub/admin/updates/check")
                            .await
                        {
                            Ok(checked) => apply_status(checked),
                            Err(err) if err.status == 429 => {
                                rate_limited = true;
                            }
                            Err(_) => {}
                        }
                        let _ = checking.try_set(false);
                    }
                    if rate_limited {
                        ctx.show_toast(
                            "warn",
                            "Channel saved. Wait a minute before re-checking GitHub.",
                        );
                    } else {
                        ctx.show_toast("ok", format!("Release channel set to {}.", saved.label()));
                    }
                }
                Err(err) => {
                    let _ = action_error.try_set(Some(err.message));
                }
            }
            let _ = saving_channel.try_set(false);
        });
    };

    let on_confirm_install = Callback::new(move |()| {
        let Some(st) = status_data.get_untracked() else {
            return;
        };
        let Some(avail) = st.available.clone() else {
            return;
        };
        if submitting_action.get_untracked()
            || is_op_active.get_untracked()
            || !release_supports_in_app_update(&st)
        {
            return;
        }
        let require_pw = st.require_password;
        let password = if require_pw {
            let raw = install_password.get_untracked();
            if raw.is_empty() {
                return;
            }
            Some(raw)
        } else {
            None
        };
        submitting_action.set(true);
        if !require_pw {
            confirm_install.set(false);
        }
        action_error.set(None);
        install_pw_error.set(None);
        poll_timed_out.set(None);

        let target_tag = avail.tag.clone();
        let avail_sig_status = avail.signature_status;
        let avail_sig_key_id = avail.signature_key_id.clone();
        let current_ver = st.current.version.clone();
        let channel = st.channel;
        let is_container_hook = st.mode == UpdateMode::Container && st.container_hook.is_some();
        let req = ApplyUpdateRequest {
            target_tag: target_tag.clone(),
            expected_current_version: current_ver.clone(),
            allow_schema_restore: false,
            acknowledge_data_loss_since: None,
            password,
        };
        spawn_local(async move {
            let res = api_post::<ApplyUpdateRequest, UpdateOperationAccepted>(
                "/api/hub/admin/updates/apply",
                &req,
            )
            .await;
            let _ = submitting_action.try_set(false);
            match res {
                Ok(accepted) => {
                    let _ = confirm_install.try_set(false);
                    let _ = install_password.try_set(String::new());
                    let op_id = accepted.operation_id.clone();
                    let op = synthetic_accepted_op(
                        &accepted,
                        channel,
                        current_ver,
                        Some(target_tag.clone()),
                        Some(avail_sig_status),
                        avail_sig_key_id,
                    );
                    let _ = tracked_op.try_set(Some(op));
                    start_polling(Some(op_id), true);
                    let msg = if is_container_hook {
                        format!("Container update hook triggered for {target_tag}.")
                    } else {
                        format!("Update to {target_tag} started.")
                    };
                    ctx.show_toast("accent", msg);
                }
                Err(err) if is_proxy_restart_err(&err) => {
                    let _ = confirm_install.try_set(false);
                    let _ = install_password.try_set(String::new());
                    let _ = install_pw_error.try_set(None);
                    let _ = poll_notice.try_set(Some(RESTARTING_LABEL.to_string()));
                    start_polling(None, true);
                }
                Err(err) => {
                    if err.code == "step_up_required" && !require_pw {
                        load_status();
                        let _ = confirm_install.try_set(true);
                        let _ = install_pw_error.try_set(Some(err.message));
                        focus_deferred("upd-install-password");
                    } else if require_pw && is_inline_step_up_err(&err) {
                        if err.code == "step_up_failed" {
                            let _ = install_password.try_set(String::new());
                        }
                        let _ = confirm_install.try_set(true);
                        let _ = install_pw_error.try_set(Some(err.message));
                        focus_deferred("upd-install-password");
                    } else {
                        let _ = confirm_install.try_set(false);
                        let _ = install_password.try_set(String::new());
                        let _ = install_pw_error.try_set(None);
                        let _ = action_error.try_set(Some(err.message));
                    }
                }
            }
        });
    });

    let on_confirm_rollback = Callback::new(move |()| {
        let Some(st) = status_data.get_untracked() else {
            return;
        };
        let Some(prev) = st.previous.clone() else {
            return;
        };
        if submitting_action.get_untracked()
            || is_op_active.get_untracked()
            || is_legacy_rollback_blocked(&st)
        {
            return;
        }
        let require_pw = st.require_password;
        let password = if require_pw {
            let raw = rollback_password.get_untracked();
            if raw.is_empty() {
                return;
            }
            Some(raw)
        } else {
            None
        };
        let want_snapshot = restore_snapshot.get_untracked() && prev.snapshot_available;
        submitting_action.set(true);
        if !require_pw {
            confirm_rollback.set(false);
        }
        action_error.set(None);
        rollback_pw_error.set(None);
        poll_timed_out.set(None);

        let target_tag = prev.tag.clone();
        let current_ver = st.current.version.clone();
        let channel = st.channel;
        let req = RollbackUpdateRequest {
            expected_current_version: current_ver.clone(),
            restore_snapshot: want_snapshot,
            password,
        };
        spawn_local(async move {
            let res = api_post::<RollbackUpdateRequest, UpdateOperationAccepted>(
                "/api/hub/admin/updates/rollback",
                &req,
            )
            .await;
            let _ = submitting_action.try_set(false);
            match res {
                Ok(accepted) => {
                    let _ = confirm_rollback.try_set(false);
                    let _ = rollback_password.try_set(String::new());
                    let op_id = accepted.operation_id.clone();
                    let op = synthetic_accepted_op(
                        &accepted,
                        channel,
                        current_ver,
                        Some(target_tag.clone()),
                        None,
                        None,
                    );
                    let _ = tracked_op.try_set(Some(op));
                    start_polling(Some(op_id), true);
                    ctx.show_toast("warn", format!("Rollback to {target_tag} started."));
                }
                Err(err) if is_proxy_restart_err(&err) => {
                    let _ = confirm_rollback.try_set(false);
                    let _ = rollback_password.try_set(String::new());
                    let _ = rollback_pw_error.try_set(None);
                    let _ = poll_notice.try_set(Some(RESTARTING_LABEL.to_string()));
                    start_polling(None, true);
                }
                Err(err) => {
                    if err.code == "step_up_required" && !require_pw {
                        load_status();
                        let _ = confirm_rollback.try_set(true);
                        let _ = rollback_pw_error.try_set(Some(err.message));
                        focus_deferred("upd-rollback-password");
                    } else if require_pw && is_inline_step_up_err(&err) {
                        if err.code == "step_up_failed" {
                            let _ = rollback_password.try_set(String::new());
                        }
                        let _ = confirm_rollback.try_set(true);
                        let _ = rollback_pw_error.try_set(Some(err.message));
                        focus_deferred("upd-rollback-password");
                    } else {
                        let _ = confirm_rollback.try_set(false);
                        let _ = rollback_password.try_set(String::new());
                        let _ = rollback_pw_error.try_set(None);
                        let _ = action_error.try_set(Some(err.message));
                    }
                }
            }
        });
    });

    let on_copy = Callback::new(move |(key, value): (&'static str, String)| {
        let seq = copy_seq.get_untracked().wrapping_add(1);
        copy_seq.set(seq);
        spawn_local(async move {
            if copy_to_clipboard(&value).await {
                let _ = copied_key.try_set(Some(key.to_string()));
                TimeoutFuture::new(2_000).await;
                if copy_seq.try_get_untracked() == Some(seq) {
                    let _ = copied_key.try_set(None);
                }
            } else {
                ctx.show_toast("warn", "Could not copy to clipboard.");
            }
        });
    });

    let toggle_log = Callback::new(move |op_id: String| {
        if open_log_id.with_untracked(|cur| cur.as_deref() == Some(op_id.as_str())) {
            open_log_id.set(None);
            return;
        }
        let seq = log_seq.get_untracked().wrapping_add(1);
        log_seq.set(seq);
        open_log_id.set(Some(op_id.clone()));
        log_loading.set(true);
        log_text.set(None);
        log_error.set(None);
        spawn_local(async move {
            let res = fetch_operation_log(&op_id).await;
            if log_seq.try_get_untracked() != Some(seq) {
                return;
            }
            let _ = log_loading.try_set(false);
            match res {
                Ok(content) => {
                    let _ = log_text.try_set(Some(content));
                }
                Err(err) => {
                    if err.status == 401 {
                        ctx.handle_session_expired();
                        return;
                    }
                    let _ = log_error.try_set(Some(err.message));
                }
            }
        });
    });

    view! {
        <>
            <section class="mh-ops-card mh-upd-hero">
                <div class="mh-upd-hero-top">
                    <div class="mh-upd-hero-lead" role="status" aria-live="polite">
                        {move || {
                            let busy =
                                initial_loading.get() || checking.get() || is_op_active.get();
                            if busy {
                                view! {
                                    <span class="mh-spinner" aria-hidden="true"></span>
                                }
                                .into_any()
                            } else {
                                let tone = status_data.with(|s| match s {
                                    None => "idle",
                                    Some(st) if st.recovery_required => "bad",
                                    Some(st) if st.update_available => "accent",
                                    Some(st) if st.pinned_ahead_of_channel => "warn",
                                    Some(st)
                                        if !st.last_check.ok && st.last_check.error.is_some() =>
                                    {
                                        "warn"
                                    }
                                    Some(st) if st.last_check.checked_at.is_some() => "ok",
                                    Some(_) => "idle",
                                });
                                view! { <Dot tone=tone /> }.into_any()
                            }
                        }}
                        <div class="mh-upd-hero-copy">
                            <div class="mh-upd-hero-title-row">
                                <h3 class="mh-upd-hero-title">
                                    {move || {
                                        if let Some(op) = current_active_op.get() {
                                            return op.state.label().to_string();
                                        }
                                        if poll_notice.with(Option::is_some) {
                                            return "Restarting server".to_string();
                                        }
                                        status_data.with(|s| match s {
                                            None if initial_loading.get() => {
                                                "Checking for updates…".to_string()
                                            }
                                            None => "Unable to check for updates".to_string(),
                                            Some(st) if st.recovery_required => {
                                                "Recovery required".to_string()
                                            }
                                            Some(st) if st.update_available => {
                                                let tag = st
                                                    .available
                                                    .as_ref()
                                                    .map(|r| r.tag.as_str())
                                                    .unwrap_or("update");
                                                format!("McHub {tag} is available")
                                            }
                                            Some(st) if st.pinned_ahead_of_channel => {
                                                "Ahead of Stable channel".to_string()
                                            }
                                            Some(st)
                                                if !st.last_check.ok
                                                    && st.last_check.error.is_some() =>
                                            {
                                                "Unable to check for updates".to_string()
                                            }
                                            Some(st) if st.last_check.checked_at.is_some() => {
                                                "McHub is up to date".to_string()
                                            }
                                            Some(_) => "Updates not checked yet".to_string(),
                                        })
                                    }}
                                </h3>
                                {move || {
                                    status_data.with(|s| {
                                        s.as_ref().map(|st| {
                                            let label = st.channel.label();
                                            let sig_chip = st
                                                .available
                                                .as_ref()
                                                .filter(|r| {
                                                    r.signature_status
                                                        != UpdateSignatureStatus::Unknown
                                                })
                                                .map(|r| sig_status_badge(r.signature_status));
                                            view! {
                                                <>
                                                    <Chip small=true class="mh-upd-chan-chip">
                                                        {label}
                                                    </Chip>
                                                    {sig_chip.map(|(tone, sig_label)| {
                                                        view! {
                                                            <Chip tone=tone xs=true>
                                                                {sig_label}
                                                            </Chip>
                                                        }
                                                    })}
                                                </>
                                            }
                                        })
                                    })
                                }}
                            </div>
                            <p class="mh-upd-hero-sub">
                                {move || {
                                    let active_target = current_active_op
                                        .get()
                                        .and_then(|op| op.to_version);
                                    status_data.with(|s| match s {
                                        None => "Reading release status from server…".to_string(),
                                        Some(st) => {
                                            let cur = format_version_label(
                                                &st.current.tag,
                                                &st.current.git_sha,
                                            );
                                            let checked_suffix =
                                                match st.last_check.checked_at.as_deref() {
                                                    Some(ts) => {
                                                        let rel = fmt_relative_time(ts);
                                                        format!(" · Checked {rel}")
                                                    }
                                                    None => String::new(),
                                                };
                                            if let Some(target) = active_target {
                                                format!("Running {cur} → Target {target}")
                                            } else if st.update_available {
                                                if let Some(avail) = st.available.as_ref() {
                                                    let tag = &avail.tag;
                                                    format!(
                                                        "Running {cur} → Target {tag}\
                                                         {checked_suffix}"
                                                    )
                                                } else {
                                                    format!("Running {cur}{checked_suffix}")
                                                }
                                            } else if checked_suffix.is_empty() {
                                                format!("Running {cur} · Never checked")
                                            } else {
                                                format!("Running {cur}{checked_suffix}")
                                            }
                                        }
                                    })
                                }}
                            </p>
                        </div>
                    </div>

                    <div class="mh-upd-hero-actions">
                        {move || {
                            let release_url = status_data.with(|s| {
                                s.as_ref()
                                    .and_then(|st| st.available.as_ref())
                                    .and_then(|r| safe_github_url(&r.html_url))
                            });
                            release_url.map(|url| {
                                view! {
                                    <a
                                        class="af-v2-btn af-v2-btn--sm"
                                        data-variant="ghost"
                                        href=url
                                        target="_blank"
                                        rel="noopener noreferrer"
                                    >
                                        <Icon name=IconName::ExternalLink class="af-icon--sm" />
                                        <span>"Release"</span>
                                    </a>
                                }
                            })
                        }}

                        <button
                            type="button"
                            class="af-v2-btn af-v2-btn--sm"
                            disabled=move || {
                                let timed_out = poll_timed_out.with(Option::is_some);
                                let can_check = status_data.with(|s| {
                                    s.as_ref().is_some_and(|st| st.capabilities.can_check)
                                });
                                !timed_out
                                    && (checking.get()
                                        || submitting_action.get()
                                        || is_op_active.get()
                                        || !can_check)
                            }
                            on:click=on_check_now
                        >
                            <span
                                class="mh-upd-spin-wrap"
                                class:mh-icon-spin=move || checking.get()
                            >
                                <Icon name=IconName::RefreshCw class="af-icon--sm" />
                            </span>
                            <span>
                                {move || if checking.get() { "Checking…" } else { "Check now" }}
                            </span>
                        </button>

                        {move || {
                            let install_tag = status_data.with(|s| {
                                let st = s.as_ref()?;
                                if st.update_available
                                    && st.capabilities.can_apply
                                    && !st.recovery_required
                                    && release_supports_in_app_update(st)
                                    && !is_op_active.get()
                                    && draft_channel.get() == st.channel
                                {
                                    st.available.as_ref().map(|r| r.tag.clone())
                                } else {
                                    None
                                }
                            });
                            install_tag.map(|tag| {
                                view! {
                                    <button
                                        id="upd-install-btn"
                                        type="button"
                                        class="af-v2-btn-primary af-v2-btn-primary--sm"
                                        aria-expanded=move || confirm_install.get().to_string()
                                        disabled=move || submitting_action.get()
                                        on:click=move |_| {
                                            confirm_rollback.set(false);
                                            install_password.set(String::new());
                                            rollback_password.set(String::new());
                                            install_pw_error.set(None);
                                            rollback_pw_error.set(None);
                                            let opening = !confirm_install.get_untracked();
                                            confirm_install.set(opening);
                                            if opening
                                                && status_data.with_untracked(|s| {
                                                    s.as_ref().is_some_and(|st| st.require_password)
                                                })
                                            {
                                                focus_deferred("upd-install-password");
                                            }
                                        }
                                    >
                                        <Icon name=IconName::Download class="af-icon--sm" />
                                        <span>{format!("Install {tag}")}</span>
                                    </button>
                                }
                            })
                        }}
                    </div>
                </div>

                {move || {
                    let sig_blocked_msg = status_data.with(|s| {
                        let st = s.as_ref()?;
                        let avail = st.available.as_ref()?;
                        if st.update_available && avail.signature_status.blocks_apply() {
                            Some(avail.signature_detail.clone().unwrap_or_else(|| {
                                "This release failed cryptographic Minisign signature \
                                 verification and cannot be installed."
                                    .to_string()
                            }))
                        } else {
                            None
                        }
                    });
                    if let Some(msg) = sig_blocked_msg {
                        return Some(
                            view! {
                                <Callout
                                    tone="bad"
                                    title="Release signature required"
                                    body=msg
                                />
                            }
                            .into_any(),
                        );
                    }
                    let manual_cli_only = status_data.with(|s| {
                        s.as_ref().is_some_and(|st| {
                            st.mode == UpdateMode::Systemd
                                && st.update_available
                                && st.capabilities.can_apply
                                && !st.recovery_required
                                && !release_supports_in_app_update(st)
                                && !is_op_active.get()
                                && draft_channel.get() == st.channel
                        })
                    });
                    manual_cli_only.then(|| {
                        view! {
                            <p class="af-v2-hint">
                                "Releases without updater_protocol >= 1 cannot be installed \
                                 in-app; update manually from the CLI."
                            </p>
                        }
                        .into_any()
                    })
                }}

                {move || {
                    if !confirm_install.get() || is_op_active.get() {
                        return None;
                    }
                    let (tag, require_pw, confirm_copy) = status_data.with(|s| {
                        let st = s.as_ref()?;
                        if st.update_available
                            && st.capabilities.can_apply
                            && !st.recovery_required
                            && release_supports_in_app_update(st)
                            && draft_channel.get() == st.channel
                        {
                            st.available.as_ref().map(|r| {
                                let copy = if st.mode == UpdateMode::Container {
                                    if let Some(hook) = st.container_hook.as_ref() {
                                        format!(
                                            "Trigger container update to {} via {} ({})? Your \
                                             container orchestrator will pull the new image and \
                                             briefly restart McHub.",
                                            r.tag,
                                            hook.kind.label(),
                                            hook.target_host
                                        )
                                    } else {
                                        format!("Trigger container update to {}?", r.tag)
                                    }
                                } else {
                                    format!(
                                        "Install {}? A verified VACUUM INTO database snapshot is \
                                         taken automatically and McHub will restart briefly while \
                                         switching slots.",
                                        r.tag
                                    )
                                };
                                (r.tag.clone(), st.require_password, copy)
                            })
                        } else {
                            None
                        }
                    })?;
                    let _ = &tag;
                    Some(view! {
                        <div class="mh-admin-chan-confirm">
                            <span class="mh-admin-chan-confirm-copy">{confirm_copy}</span>
                            {require_pw.then(|| {
                                render_password_confirm_field(PasswordFieldProps {
                                    input_id: "upd-install-password",
                                    error_id: "upd-install-password-err",
                                    password: install_password,
                                    error: install_pw_error,
                                    disabled: submitting_action,
                                    on_submit: on_confirm_install,
                                })
                            })}
                            <div class="mh-admin-chan-confirm-btns">
                                <button
                                    type="button"
                                    class="af-v2-btn af-v2-btn--sm"
                                    data-variant="ghost"
                                    disabled=move || submitting_action.get()
                                    on:click=move |_| {
                                        confirm_install.set(false);
                                        install_password.set(String::new());
                                        install_pw_error.set(None);
                                        focus_by_id("upd-install-btn");
                                    }
                                >
                                    "Cancel"
                                </button>
                                <button
                                    type="button"
                                    class="af-v2-btn-primary af-v2-btn-primary--sm"
                                    disabled=move || {
                                        submitting_action.get()
                                            || (require_pw
                                                && install_password.with(String::is_empty))
                                    }
                                    on:click=move |_| on_confirm_install.run(())
                                >
                                    <span>
                                        {move || {
                                            if submitting_action.get() {
                                                "Starting…"
                                            } else {
                                                "Confirm install"
                                            }
                                        }}
                                    </span>
                                </button>
                            </div>
                        </div>
                    })
                }}

                {move || {
                    let op_opt = current_active_op.get();
                    let notice_active = poll_notice.with(Option::is_some);
                    if op_opt.is_none() && !notice_active {
                        return None;
                    }
                    let (pct, diag) = match op_opt {
                        Some(op) => (
                            op.state.progress_percent(),
                            format!(
                                "State: {} · Operation: {}",
                                op.state.label(),
                                short_id(&op.id)
                            ),
                        ),
                        None => (85u8, "State: Waiting for server readiness".to_string()),
                    };
                    Some(view! {
                        <div class="mh-upd-progress">
                            <div
                                class="af-v2-meter"
                                role="progressbar"
                                aria-label="Update progress"
                                aria-valuemin="0"
                                aria-valuemax="100"
                                aria-valuenow=pct.to_string()
                            >
                                <div
                                    class="af-v2-meter-fill"
                                    style:width=move || format!("{pct}%")
                                ></div>
                            </div>
                            <div class="mh-upd-diag">{diag}</div>
                        </div>
                    })
                }}

                {move || {
                    // Single priority-ordered callout slot inside the hero card.
                    if let Some(timeout_msg) = poll_timed_out.get() {
                        return Some(view! {
                            <Callout
                                tone="warn"
                                title="Update status unverified"
                                body=timeout_msg
                            />
                        });
                    }
                    if let Some(notice) = poll_notice.get() {
                        return Some(view! {
                            <Callout
                                tone="accent"
                                title=notice
                                body="Status will refresh automatically once McHub reports ready."
                            />
                        });
                    }
                    if let Some(err) = action_error.get() {
                        return Some(view! {
                            <Callout tone="bad" title="Update request failed" body=err />
                        });
                    }
                    let st = status_data.get()?;
                    if st.recovery_required {
                        let body = st
                            .operation
                            .as_ref()
                            .and_then(|o| o.error.clone())
                            .filter(|e| !e.trim().is_empty())
                            .unwrap_or_else(|| {
                                "The host updater reported an interrupted or incomplete switch. \
                                 Inspect host updater logs and systemd service health before \
                                 retrying."
                                    .to_string()
                            });
                        return Some(view! {
                            <Callout tone="bad" title="Recovery required" body=body />
                        });
                    }
                    let terminal_op = tracked_op.get().or(st.operation).filter(|o| {
                        o.state.is_terminal() && o.state != UpdateOperationState::Succeeded
                    });
                    if let Some(op) = terminal_op {
                        let (tone, title, fallback) = match op.state {
                            UpdateOperationState::RolledBack => (
                                "warn",
                                "Update rolled back",
                                "The updated build did not complete startup checks and McHub \
                                 restored the previous slot.",
                            ),
                            _ => (
                                "bad",
                                op.state.label(),
                                "Review the operation receipt log below for details.",
                            ),
                        };
                        let body = op
                            .error
                            .filter(|e| !e.trim().is_empty())
                            .unwrap_or_else(|| fallback.to_string());
                        return Some(view! {
                            <Callout tone=tone title=title body=body />
                        });
                    }
                    if !st.last_check.ok {
                        if let Some(err) = st.last_check.error.filter(|e| !e.trim().is_empty()) {
                            let body = match st.last_check.rate_limited_until.as_deref() {
                                Some(until) if !until.trim().is_empty() => {
                                    format!("{err} Rate limited until {}.", fmt_date_time(until))
                                }
                                _ => err,
                            };
                            return Some(view! {
                                <Callout
                                    tone="warn"
                                    title="Unable to check for updates"
                                    body=body
                                />
                            });
                        }
                    }
                    None
                }}
            </section>

            {move || {
                let Some(st) = status_data.get() else {
                    return initial_loading
                        .get()
                        .then(|| {
                            view! {
                                <div
                                    class="mh-ops-skeleton"
                                    aria-busy="true"
                                    aria-label="Loading update details"
                                >
                                    <div class="af-v2-skeleton mh-skeleton--tile"></div>
                                    <div class="af-v2-skeleton mh-skeleton--row"></div>
                                    <div class="af-v2-skeleton mh-skeleton--row"></div>
                                </div>
                            }
                        })
                        .into_any();
                };

                let saved_channel = st.channel;
                let can_change_channel = st.capabilities.can_change_channel;
                let can_rollback = st.capabilities.can_rollback;
                let require_pw = st.require_password;
                let rollback_blocked = is_legacy_rollback_blocked(&st);
                let pinned_ahead = st.pinned_ahead_of_channel;

                let mode_callout = render_mode_callout(&st, copied_key, on_copy);

                let current_build_val = {
                    let sha = short_sha(&st.current.git_sha);
                    if sha.is_empty() || sha == "unknown" {
                        st.current.tag.clone()
                    } else {
                        format!("{} · {sha}", st.current.tag)
                    }
                };
                let latest_val = match st.available.as_ref() {
                    Some(avail) => avail.tag.clone(),
                    None if !st.last_check.ok && st.last_check.error.is_some() => {
                        "Unavailable".to_string()
                    }
                    None if st.last_check.checked_at.is_some() => "Up to date".to_string(),
                    None => "Not checked".to_string(),
                };
                let arch_val = format_built_arch(&st.current.arch, &st.current.built_at);
                let mode_val = st.mode.label().to_string();
                let schema_val = format!(
                    "v{} (min reader v{})",
                    st.current.db_schema_version, st.current.db_min_reader_version
                );
                let last_checked_val = st
                    .last_check
                    .checked_at
                    .as_deref()
                    .map(fmt_relative_time)
                    .unwrap_or_else(|| "Never".to_string());
                let sig_policy_val = match st
                    .available
                    .as_ref()
                    .and_then(|r| r.signature_key_id.as_deref())
                {
                    Some(kid) => format!("{} ({kid})", st.signature_policy.label()),
                    None => st.signature_policy.label().to_string(),
                };
                let (auto_window_val, auto_window_sub) = match st.auto_window.as_ref() {
                    Some(aw) => {
                        let next_fmt = fmt_date_time(&aw.next_start_at);
                        let sub = if aw.active_now {
                            format!("Active now · Next: {next_fmt} (local time)")
                        } else {
                            format!("Next: {next_fmt} (local time)")
                        };
                        (format!("{} UTC", aw.window), Some(sub))
                    }
                    None => ("Manual only".to_string(), None),
                };
                let is_container_mode = st.mode == UpdateMode::Container;
                let container_rollback_cmd = st
                    .rollback_pull_command
                    .clone()
                    .filter(|s| !s.trim().is_empty());

                let previous_slot = st.previous.clone();
                let notes_entry = st.available.as_ref().and_then(|r| {
                    let trimmed = r.notes_text.trim();
                    (!trimmed.is_empty()).then(|| {
                        (
                            r.tag.clone(),
                            r.published_at.as_deref().map(fmt_date_time),
                            r.notes_text.clone(),
                        )
                    })
                });
                let recent_ops = st.recent_operations.clone();
                let recent_count = recent_ops.len();
                let skipped_list = st.skipped.clone();

                view! {
                    <>
                        {mode_callout}

                        <section class="mh-ops-card">
                            <div class="mh-ops-bar">
                                <h3 class="mh-ops-card-title">"Release channel"</h3>
                                <span class="mh-ops-caption">"Applies on save & next check"</span>
                            </div>

                            <fieldset
                                class="mh-upd-fieldset"
                                disabled=move || {
                                    !can_change_channel
                                        || saving_channel.get()
                                        || is_op_active.get()
                                }
                            >
                                <legend class="af-sr-only">"Release channel"</legend>

                                <label
                                    class="mh-channel-choice"
                                    class:mh-channel-choice--active=move || {
                                        draft_channel.get() == UpdateChannel::Stable
                                    }
                                >
                                    <input
                                        type="radio"
                                        class="mh-channel-radio"
                                        name="mchub-update-channel"
                                        value="stable"
                                        prop:checked=move || {
                                            draft_channel.get() == UpdateChannel::Stable
                                        }
                                        on:change=move |_| {
                                            draft_channel.set(UpdateChannel::Stable);
                                            draft_dirty.set(UpdateChannel::Stable != saved_channel);
                                            confirm_install.set(false);
                                            install_password.set(String::new());
                                        }
                                    />
                                    <span class="mh-radio-dot" aria-hidden="true"></span>
                                    <span class="mh-channel-copy">
                                        <span class="mh-channel-head">
                                            <span class="mh-channel-name">"Stable"</span>
                                            <Chip tone="ok" xs=true>"Recommended"</Chip>
                                        </span>
                                        <span class="mh-channel-desc">
                                            "Tagged, checksum-verified releases from main for \
                                             everyday household reliability."
                                        </span>
                                    </span>
                                </label>

                                <label
                                    class="mh-channel-choice"
                                    class:mh-channel-choice--active=move || {
                                        draft_channel.get() == UpdateChannel::Nightly
                                    }
                                >
                                    <input
                                        type="radio"
                                        class="mh-channel-radio"
                                        name="mchub-update-channel"
                                        value="nightly"
                                        prop:checked=move || {
                                            draft_channel.get() == UpdateChannel::Nightly
                                        }
                                        on:change=move |_| {
                                            let next = UpdateChannel::Nightly;
                                            draft_channel.set(next);
                                            draft_dirty.set(next != saved_channel);
                                            confirm_install.set(false);
                                            install_password.set(String::new());
                                        }
                                    />
                                    <span class="mh-radio-dot" aria-hidden="true"></span>
                                    <span class="mh-channel-copy">
                                        <span class="mh-channel-head">
                                            <span class="mh-channel-name">"Nightly"</span>
                                            <Chip tone="warn" xs=true>"Pre-release"</Chip>
                                        </span>
                                        <span class="mh-channel-desc">
                                            "Automated builds triggered by every update to the \
                                             repo. Gets features and fixes first, and may change \
                                             between tags."
                                        </span>
                                    </span>
                                </label>
                            </fieldset>

                            {move || {
                                let leaving_nightly = saved_channel == UpdateChannel::Nightly
                                    && draft_channel.get() == UpdateChannel::Stable;
                                (leaving_nightly || pinned_ahead).then(|| {
                                    view! {
                                        <Callout
                                            tone="warn"
                                            title="Leaving Nightly waits for the next newer \
                                                   Stable release"
                                            body="Switching channels never automatically \
                                                  downgrades your database. McHub stays on your \
                                                  current build until a higher-numbered Stable \
                                                  release ships, unless you use Rollback below to \
                                                  restore the prior slot."
                                        />
                                    }
                                })
                            }}

                            <div class="mh-upd-channel-foot">
                                <button
                                    type="button"
                                    class="af-v2-btn af-v2-btn--sm"
                                    data-variant="ghost"
                                    disabled=move || {
                                        draft_channel.get() == saved_channel
                                            || !can_change_channel
                                            || saving_channel.get()
                                            || is_op_active.get()
                                    }
                                    on:click=move |_| {
                                        draft_channel.set(saved_channel);
                                        draft_dirty.set(false);
                                    }
                                >
                                    "Reset"
                                </button>
                                <button
                                    type="button"
                                    class="af-v2-btn-primary af-v2-btn-primary--sm"
                                    disabled=move || {
                                        draft_channel.get() == saved_channel
                                            || !can_change_channel
                                            || saving_channel.get()
                                            || is_op_active.get()
                                    }
                                    on:click=on_save_channel
                                >
                                    <span>
                                        {move || {
                                            if saving_channel.get() {
                                                "Saving…"
                                            } else {
                                                "Save channel"
                                            }
                                        }}
                                    </span>
                                </button>
                            </div>
                        </section>

                        <dl class="af-v2-facts mh-ops-facts mh-upd-facts">
                            <div class="af-v2-fact">
                                <dt class="af-v2-fact-label">"Current build"</dt>
                                <dd class="af-v2-fact-value mh-upd-mono">{current_build_val}</dd>
                            </div>
                            <div class="af-v2-fact">
                                <dt class="af-v2-fact-label">"Latest on channel"</dt>
                                <dd class="af-v2-fact-value mh-upd-mono">{latest_val}</dd>
                            </div>
                            <div class="af-v2-fact">
                                <dt class="af-v2-fact-label">"Target arch"</dt>
                                <dd class="af-v2-fact-value">{arch_val}</dd>
                            </div>
                            <div class="af-v2-fact">
                                <dt class="af-v2-fact-label">"Update mode"</dt>
                                <dd class="af-v2-fact-value">{mode_val}</dd>
                            </div>
                            <div class="af-v2-fact">
                                <dt class="af-v2-fact-label">"DB schema"</dt>
                                <dd class="af-v2-fact-value mh-upd-mono">{schema_val}</dd>
                            </div>
                            <div class="af-v2-fact">
                                <dt class="af-v2-fact-label">"Last checked"</dt>
                                <dd class="af-v2-fact-value">{last_checked_val}</dd>
                            </div>
                            <div class="af-v2-fact">
                                <dt class="af-v2-fact-label">"Signature policy"</dt>
                                <dd class="af-v2-fact-value mh-upd-mono">{sig_policy_val}</dd>
                            </div>
                            <div class="af-v2-fact">
                                <dt class="af-v2-fact-label">"Auto-update window"</dt>
                                <dd class="af-v2-fact-value">
                                    <span class="mh-upd-mono">{auto_window_val}</span>
                                    {auto_window_sub.map(|sub| {
                                        view! {
                                            <span class="mh-upd-fact-sub">{sub}</span>
                                        }
                                    })}
                                </dd>
                            </div>
                        </dl>

                        <section class="mh-ops-card mh-upd-readiness">
                            <div class="mh-ops-bar">
                                <div class="mh-upd-ready-head">
                                    <h3 class="mh-ops-card-title">"Update readiness"</h3>
                                    {move || {
                                        readiness_data.with(|r| {
                                            r.as_ref().map(|resp| {
                                                let tone = readiness_tone(resp.overall);
                                                let label = readiness_overall_label(resp.overall);
                                                view! {
                                                    <Chip tone=tone xs=true>{label}</Chip>
                                                }
                                            })
                                        })
                                    }}
                                </div>
                                <button
                                    type="button"
                                    class="af-v2-btn af-v2-btn--xs mh-upd-recheck-btn"
                                    data-variant="ghost"
                                    aria-disabled=move || readiness_loading.get().to_string()
                                    on:click=move |_| load_readiness()
                                >
                                    <span
                                        class="mh-upd-spin-wrap"
                                        class:mh-icon-spin=move || readiness_loading.get()
                                    >
                                        <Icon name=IconName::RefreshCw class="af-icon--sm" />
                                    </span>
                                    <span>
                                        {move || {
                                            if readiness_loading.get() {
                                                "Checking…"
                                            } else {
                                                "Re-check"
                                            }
                                        }}
                                    </span>
                                </button>
                            </div>

                            <span class="af-sr-only" role="status" aria-live="polite">
                                {move || readiness_notice.get()}
                            </span>

                            {move || {
                                if readiness_error.with(Option::is_some) {
                                    return view! {
                                        <Callout
                                            tone="warn"
                                            title="Could not load readiness checks"
                                            body="Couldn't run the pre-update checks. Select Re-check to try again."
                                        />
                                    }
                                    .into_any();
                                }
                                let Some(resp) = readiness_data.get() else {
                                    return view! {
                                        <p class="af-v2-hint">"Checking host update readiness…"</p>
                                    }
                                    .into_any();
                                };
                                view! {
                                    <ul class="mh-upd-ready-list" aria-label="Update readiness checks">
                                        {resp
                                            .checks
                                            .into_iter()
                                            .map(|chk| {
                                                let tone = readiness_tone(chk.status);
                                                let badge = chk.status.label();
                                                let detail = chk
                                                    .detail
                                                    .filter(|d| !d.trim().is_empty());
                                                view! {
                                                    <li class="mh-upd-ready-row">
                                                        <div class="mh-upd-ready-top">
                                                            <div class="mh-upd-ready-label">
                                                                <Dot tone=tone />
                                                                <span class="mh-upd-ready-title">
                                                                    {chk.title}
                                                                </span>
                                                            </div>
                                                            <Chip tone=tone xs=true>{badge}</Chip>
                                                        </div>
                                                        <p class="mh-upd-ready-summary">
                                                            {chk.summary}
                                                        </p>
                                                        {detail.map(|d| {
                                                            view! {
                                                                <code class="mh-upd-ready-detail">
                                                                    {d}
                                                                </code>
                                                            }
                                                        })}
                                                    </li>
                                                }
                                            })
                                            .collect_view()}
                                    </ul>
                                }
                                .into_any()
                            }}
                        </section>

                        <section class="mh-ops-card">
                            <div class="mh-ops-bar">
                                <h3 class="mh-ops-card-title">
                                    {if is_container_mode {
                                        "Container rollback"
                                    } else {
                                        "Rollback slot"
                                    }}
                                </h3>
                                {(!is_container_mode).then(|| previous_slot.as_ref().map(|prev| {
                                    let btn_label = format!("Roll back to {}", prev.tag);
                                    view! {
                                        <button
                                            id="upd-rollback-btn"
                                            type="button"
                                            class="af-v2-btn af-v2-btn--sm"
                                            data-variant="ghost"
                                            data-tone="warn"
                                            aria-expanded=move || {
                                                confirm_rollback.get().to_string()
                                            }
                                            disabled=move || {
                                                !can_rollback
                                                    || rollback_blocked
                                                    || is_op_active.get()
                                                    || submitting_action.get()
                                            }
                                            on:click=move |_| {
                                                confirm_install.set(false);
                                                restore_snapshot.set(false);
                                                install_password.set(String::new());
                                                rollback_password.set(String::new());
                                                install_pw_error.set(None);
                                                rollback_pw_error.set(None);
                                                let opening = !confirm_rollback.get_untracked();
                                                confirm_rollback.set(opening);
                                                if opening
                                                    && status_data.with_untracked(|s| {
                                                        s.as_ref()
                                                            .is_some_and(|st| st.require_password)
                                                    })
                                                {
                                                    focus_deferred("upd-rollback-password");
                                                }
                                            }
                                        >
                                            <Icon name=IconName::ArrowDown class="af-icon--sm" />
                                            <span>{btn_label}</span>
                                        </button>
                                    }
                                }))}
                            </div>

                            {if is_container_mode {
                                match container_rollback_cmd {
                                    Some(cmd) => view! {
                                        <div class="mh-upd-container-rb">
                                            <p class="af-v2-hint">
                                                "To roll back a container deployment, pull the \
                                                 previous image tag below and recreate your \
                                                 container."
                                            </p>
                                            {render_copyable_command(
                                                "rollback-pull",
                                                cmd,
                                                "Copy container rollback image pull command",
                                                copied_key,
                                                on_copy,
                                            )}
                                        </div>
                                    }
                                    .into_any(),
                                    None => view! {
                                        <p class="af-v2-hint">
                                            "Pull a previous image tag from GHCR and recreate \
                                             your container to roll back."
                                        </p>
                                    }
                                    .into_any(),
                                }
                            } else {
                                match previous_slot {
                                    Some(prev) => {
                                        let confirm_tag = prev.tag.clone();
                                        let snapshot_avail = prev.snapshot_available;
                                        let snap_meta =
                                            prev.snapshot_created_at.as_deref().map(|ts| {
                                                match prev.snapshot_schema_version {
                                                    Some(sv) => format!(
                                                        "Snapshot saved {} (schema v{sv})",
                                                        fmt_date_time(ts)
                                                    ),
                                                    None => {
                                                        format!("Snapshot saved {}", fmt_date_time(ts))
                                                    }
                                                }
                                            });
                                        view! {
                                            <>
                                                <div class="mh-ops-list-row">
                                                    <div class="mh-upd-slot-copy">
                                                        <strong class="mh-upd-mono">{prev.tag}</strong>
                                                        {snap_meta.map(|m| {
                                                            view! {
                                                                <span class="mh-ops-subtext">{m}</span>
                                                            }
                                                        })}
                                                        {rollback_blocked.then(|| {
                                                            view! {
                                                                <span class="mh-ops-subtext">
                                                                    "Previous slot predates the \
                                                                     internal updater; roll back from \
                                                                     the CLI with --force."
                                                                </span>
                                                            }
                                                        })}
                                                    </div>
                                                    <div class="mh-upd-slot-chips">
                                                        {prev.db_schema_version.map(|sv| {
                                                            view! {
                                                                <Chip xs=true class="mh-upd-chan-chip">
                                                                    {format!("Schema v{sv}")}
                                                                </Chip>
                                                            }
                                                        })}
                                                        {snapshot_avail.then(|| {
                                                            view! {
                                                                <Chip tone="ok" xs=true>
                                                                    "Snapshot ready"
                                                                </Chip>
                                                            }
                                                        })}
                                                    </div>
                                                </div>
                                                {move || {
                                                    let show = confirm_rollback.get()
                                                        && !rollback_blocked
                                                        && !is_op_active.get();
                                                    show.then(|| {
                                                        render_rollback_confirm(RollbackConfirmProps {
                                                            confirm_tag: confirm_tag.clone(),
                                                            snapshot_avail,
                                                            restore_snapshot,
                                                            confirm_rollback,
                                                            rollback_password: require_pw
                                                                .then_some(rollback_password),
                                                            rollback_pw_error,
                                                            submitting_action,
                                                            on_submit: on_confirm_rollback,
                                                        })
                                                    })
                                                }}
                                            </>
                                        }
                                        .into_any()
                                    }
                                    None => view! {
                                        <p class="af-v2-hint">
                                            "No previous release slot is recorded on this host yet."
                                        </p>
                                    }
                                    .into_any(),
                                }
                            }}
                        </section>

                        {notes_entry.map(|(tag, published, notes)| {
                            let summary = match published.filter(|d| d != "—") {
                                Some(date) => format!("Release notes — {tag} · {date}"),
                                None => format!("Release notes — {tag}"),
                            };
                            view! {
                                <details class="mh-ops-details mh-upd-details">
                                    <summary class="mh-ops-details-summary">{summary}</summary>
                                    <pre
                                        class="mh-upd-notes"
                                        tabindex="0"
                                        role="region"
                                        aria-label="Release notes"
                                    >
                                        {notes}
                                    </pre>
                                </details>
                            }
                        })}

                        <details class="mh-ops-details mh-upd-details">
                            <summary class="mh-ops-details-summary">
                                {if recent_count > 0 {
                                    format!("Recent update receipts ({recent_count})")
                                } else {
                                    "Recent update receipts".to_string()
                                }}
                            </summary>
                            {if recent_ops.is_empty() {
                                view! {
                                    <p class="af-v2-hint">
                                        "No update operations have been recorded yet."
                                    </p>
                                }
                                .into_any()
                            } else {
                                view! {
                                    <div class="mh-ops-list">
                                        {recent_ops
                                            .into_iter()
                                            .map(|op| {
                                                render_receipt_row(
                                                    op,
                                                    open_log_id,
                                                    log_loading,
                                                    log_text,
                                                    log_error,
                                                    toggle_log,
                                                )
                                            })
                                            .collect_view()}
                                    </div>
                                }
                                .into_any()
                            }}
                        </details>

                        {(!skipped_list.is_empty()).then(|| {
                            let count = skipped_list.len();
                            view! {
                                <details class="mh-ops-details mh-upd-details">
                                    <summary class="mh-ops-details-summary">
                                        {format!("Skipped releases ({count})")}
                                    </summary>
                                    <div class="mh-ops-list">
                                        {skipped_list.into_iter().map(|sk| {
                                            view! {
                                                <div class="mh-audit-row">
                                                    <div class="mh-audit-head mh-upd-receipt-head">
                                                        <code class="mh-upd-mono">{sk.tag}</code>
                                                        <Chip tone="warn" xs=true>{sk.reason}</Chip>
                                                    </div>
                                                    {(!sk.detail.trim().is_empty()).then(|| {
                                                        view! {
                                                            <div class="mh-ops-subtext">
                                                                {sk.detail}
                                                            </div>
                                                        }
                                                    })}
                                                </div>
                                            }
                                        }).collect_view()}
                                    </div>
                                </details>
                            }
                        })}
                    </>
                }
                .into_any()
            }}
        </>
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn github_release_url_requires_exact_https_prefix() {
        assert_eq!(
            safe_github_url("https://github.com/org/mchub/releases/tag/v0.2.0").as_deref(),
            Some("https://github.com/org/mchub/releases/tag/v0.2.0")
        );
        assert_eq!(safe_github_url("http://github.com/org/mchub"), None);
        assert_eq!(safe_github_url("javascript:alert(1)"), None);
        assert_eq!(safe_github_url("https://evil.example/github.com/x"), None);
    }

    #[test]
    fn short_helpers_handle_ascii_and_multibyte_safely() {
        assert_eq!(short_sha("abcdef1234567890"), "abcdef1");
        assert_eq!(short_id("12345678-90ab"), "12345678");
        assert_eq!(short_sha("abc"), "abc");
        assert_eq!(short_id("ééééééééé"), "éééééééé");
    }

    #[test]
    fn restart_status_matches_transient_gateway_and_network_codes() {
        assert!(is_restart_status(0));
        assert!(is_restart_status(502));
        assert!(is_restart_status(503));
        assert!(is_restart_status(504));
        assert!(!is_restart_status(401));
        assert!(!is_restart_status(500));
    }
}
