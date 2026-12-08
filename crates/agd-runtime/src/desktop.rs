//! Linux AT-SPI / `computer-use-linux` effector and fail-closed active-window
//! allowlist gate (`ARCHITECTURE.md` §8.1).

use std::path::PathBuf;
use std::process::Stdio;
use std::sync::Arc;
use std::time::Duration;

use agd_core::policy::{ActionCategory, DesktopAllowlist, PolicyVerdict};
use agd_core::schema::{AttentionLane, TaintLevel, ToolDef};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use thiserror::Error;
use tokio::process::Command;

use crate::engine::{
    DeferredToolSpec, EngineError, EngineFuture, RawToolOutput, ToolExecutionContext, ToolExecutor,
};

const DEFAULT_BACKEND_TIMEOUT_MS: u64 = 15_000;
const ENV_ALLOWLIST: &[&str] = &["PATH", "LANG", "TERM"];

/// Additional sensitive system/auth window class fragments blocked even when not
/// enumerated in `agd_core::policy::DesktopAllowlist`'s default terminal/browser/vault sets.
const EXTRA_SENSITIVE_WINDOW_FRAGMENTS: &[&str] = &[
    "polkit",
    "pkexec",
    "pinentry",
    "gcr-prompter",
    "ssh-askpass",
    "gnome-keyring",
    "kwallet",
];

/// Errors returned by active-window inspection, gating, and desktop backend execution.
#[derive(Debug, Error)]
pub enum DesktopError {
    #[error("active window unknown: {0}")]
    WindowUnknown(String),
    #[error("desktop action blocked on window '{window}': {reason}")]
    Blocked { window: String, reason: String },
    #[error("desktop action escalated to {lane:?}: {reason}")]
    Escalated { lane: AttentionLane, reason: String },
    #[error("desktop backend '{backend}' failed: {message}")]
    Backend { backend: String, message: String },
    #[error("invalid desktop action: {0}")]
    InvalidAction(String),
    #[error("I/O error: {0}")]
    Io(#[from] std::io::Error),
    #[error("JSON error: {0}")]
    Json(#[from] serde_json::Error),
}

pub type Result<T> = std::result::Result<T, DesktopError>;

/// Metadata describing the currently focused desktop window.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ActiveWindowInfo {
    pub wm_class: String,
    pub title: String,
    pub pid: Option<u32>,
    pub display: Option<String>,
}

/// Asynchronous inspector that resolves the active desktop window before any action runs.
pub trait WindowInspector: Send + Sync {
    fn inspect_active_window(&self) -> EngineFuture<'_, Result<ActiveWindowInfo>>;
}

/// Active-window inspector backed by `xprop` on an isolated or host X11 `DISPLAY`.
#[derive(Debug, Clone)]
pub struct XpropWindowInspector {
    display: Option<String>,
    xprop_bin: PathBuf,
}

impl XpropWindowInspector {
    pub fn new(display: Option<String>) -> Self {
        Self {
            display,
            xprop_bin: PathBuf::from("xprop"),
        }
    }

    pub fn with_binary(display: Option<String>, xprop_bin: impl Into<PathBuf>) -> Self {
        Self {
            display,
            xprop_bin: xprop_bin.into(),
        }
    }

    fn effective_display(&self) -> Result<String> {
        self.display
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(ToString::to_string)
            .or_else(|| {
                std::env::var("DISPLAY")
                    .ok()
                    .map(|s| s.trim().to_string())
                    .filter(|s| !s.is_empty())
            })
            .ok_or_else(|| {
                DesktopError::WindowUnknown("no X11 DISPLAY configured for xprop inspection".into())
            })
    }

    async fn run_xprop(&self, display: &str, args: &[&str]) -> Result<String> {
        let mut cmd = Command::new(&self.xprop_bin);
        cmd.args(args)
            .env_clear()
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .kill_on_drop(true);

        if let Some(path) = std::env::var_os("PATH") {
            cmd.env("PATH", path);
        }
        cmd.env("DISPLAY", display);

        let output = tokio::time::timeout(Duration::from_secs(5), cmd.output())
            .await
            .map_err(|_| DesktopError::WindowUnknown("xprop inspection timed out".to_string()))?
            .map_err(|err| {
                DesktopError::WindowUnknown(format!("failed to spawn xprop: {err}"))
            })?;

        if !output.status.success() {
            let stderr = String::from_utf8_lossy(&output.stderr).trim().to_string();
            return Err(DesktopError::WindowUnknown(if stderr.is_empty() {
                format!("xprop exited with status {}", output.status)
            } else {
                format!("xprop failed ({}): {stderr}", output.status)
            }));
        }

        Ok(String::from_utf8_lossy(&output.stdout).into_owned())
    }
}

impl WindowInspector for XpropWindowInspector {
    fn inspect_active_window(&self) -> EngineFuture<'_, Result<ActiveWindowInfo>> {
        Box::pin(async move {
            let display = self.effective_display()?;
            let root_out = self
                .run_xprop(&display, &["-root", "_NET_ACTIVE_WINDOW"])
                .await?;
            let window_id = parse_active_window_id(&root_out)?;
            let win_out = self
                .run_xprop(
                    &display,
                    &[
                        "-id",
                        &window_id,
                        "WM_CLASS",
                        "_NET_WM_NAME",
                        "WM_NAME",
                        "_NET_WM_PID",
                    ],
                )
                .await?;
            parse_xprop_window_properties(&win_out, Some(display))
        })
    }
}

fn parse_active_window_id(output: &str) -> Result<String> {
    for token in output.split_whitespace() {
        let cleaned = token.trim_end_matches(',');
        if let Some(hex) = cleaned.strip_prefix("0x")
            && !hex.is_empty()
            && hex.chars().all(|c| c.is_ascii_hexdigit())
        {
            let value = u64::from_str_radix(hex, 16).unwrap_or(0);
            if value == 0 {
                return Err(DesktopError::WindowUnknown(
                    "_NET_ACTIVE_WINDOW reported null window id 0x0".to_string(),
                ));
            }
            return Ok(cleaned.to_string());
        }
    }
    Err(DesktopError::WindowUnknown(
        "could not parse window id from xprop _NET_ACTIVE_WINDOW output".to_string(),
    ))
}

fn parse_xprop_window_properties(
    output: &str,
    display: Option<String>,
) -> Result<ActiveWindowInfo> {
    let mut wm_class: Option<String> = None;
    let mut net_title: Option<String> = None;
    let mut legacy_title: Option<String> = None;
    let mut pid: Option<u32> = None;

    for line in output.lines() {
        let trimmed = line.trim();
        if let Some(rest) = trimmed.strip_prefix("WM_CLASS") {
            if let Some((_, rhs)) = rest.split_once('=') {
                let strings = extract_quoted_strings(rhs);
                if let Some(class_name) = strings.last().or_else(|| strings.first()) {
                    let candidate = class_name.trim();
                    if !candidate.is_empty() {
                        wm_class = Some(candidate.to_string());
                    }
                }
            }
        } else if let Some(rest) = trimmed.strip_prefix("_NET_WM_NAME") {
            if let Some((_, rhs)) = rest.split_once('=') {
                let strings = extract_quoted_strings(rhs);
                if let Some(t) = strings.first() {
                    net_title = Some(t.clone());
                }
            }
        } else if let Some(rest) = trimmed.strip_prefix("WM_NAME") {
            if let Some((_, rhs)) = rest.split_once('=') {
                let strings = extract_quoted_strings(rhs);
                if let Some(t) = strings.first() {
                    legacy_title = Some(t.clone());
                }
            }
        } else if let Some(rest) = trimmed.strip_prefix("_NET_WM_PID")
            && let Some((_, rhs)) = rest.split_once('=')
        {
            pid = rhs.trim().parse::<u32>().ok();
        }
    }

    let wm_class = wm_class.ok_or_else(|| {
        DesktopError::WindowUnknown("active window has no WM_CLASS property".to_string())
    })?;

    Ok(ActiveWindowInfo {
        wm_class,
        title: net_title.or(legacy_title).unwrap_or_default(),
        pid,
        display,
    })
}

fn extract_quoted_strings(input: &str) -> Vec<String> {
    let mut results = Vec::new();
    let mut current = String::new();
    let mut in_quotes = false;
    let mut escaped = false;

    for ch in input.chars() {
        if !in_quotes {
            if ch == '"' {
                in_quotes = true;
                current.clear();
            }
            continue;
        }
        if escaped {
            current.push(ch);
            escaped = false;
        } else if ch == '\\' {
            escaped = true;
        } else if ch == '"' {
            in_quotes = false;
            results.push(current.clone());
        } else {
            current.push(ch);
        }
    }

    results
}

/// Deterministic [`WindowInspector`] returning a fixed [`ActiveWindowInfo`] or `WindowUnknown`
/// error for tests.
#[derive(Debug, Clone)]
pub struct StaticWindowInspector {
    outcome: std::result::Result<ActiveWindowInfo, String>,
}

impl StaticWindowInspector {
    pub fn fixed(info: ActiveWindowInfo) -> Self {
        Self { outcome: Ok(info) }
    }

    pub fn unknown(reason: impl Into<String>) -> Self {
        Self {
            outcome: Err(reason.into()),
        }
    }
}

impl WindowInspector for StaticWindowInspector {
    fn inspect_active_window(&self) -> EngineFuture<'_, Result<ActiveWindowInfo>> {
        Box::pin(async move {
            match &self.outcome {
                Ok(info) => Ok(info.clone()),
                Err(reason) => Err(DesktopError::WindowUnknown(reason.clone())),
            }
        })
    }
}

/// Typed Linux desktop automation actions exposed via the `desktop:computer_use` tool.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "action", rename_all = "snake_case")]
pub enum DesktopAction {
    SnapshotTree { max_depth: Option<u32> },
    Click { x: i32, y: i32, button: Option<String> },
    TypeText { text: String },
    KeyCombo { keys: String },
    Screenshot,
}

impl DesktopAction {
    fn validate(&self) -> Result<()> {
        match self {
            Self::Click { button: Some(b), .. } if b.trim().is_empty() => {
                Err(DesktopError::InvalidAction(
                    "click button must not be empty".to_string(),
                ))
            }
            Self::KeyCombo { keys } if keys.trim().is_empty() => {
                Err(DesktopError::InvalidAction(
                    "key_combo keys must not be empty".to_string(),
                ))
            }
            _ => Ok(()),
        }
    }
}

/// Outcome of the fail-closed active-window safety gate before a desktop action runs.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum DesktopCheckOutcome {
    Allowed(ActiveWindowInfo),
    EscalateNow {
        reason: String,
        window: Option<ActiveWindowInfo>,
        lane: AttentionLane,
    },
    Blocked {
        reason: String,
        window: Option<ActiveWindowInfo>,
    },
}

/// Output returned by a [`DesktopBackend`] before `DesktopController` enforces taint tagging.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DesktopBackendOutput {
    pub content: String,
    pub is_error: bool,
    pub exit_code: Option<i32>,
}

/// Pluggable Linux desktop automation backend (`computer-use-linux` CLI or test double).
pub trait DesktopBackend: Send + Sync {
    fn execute_action<'a>(
        &'a self,
        action: &'a DesktopAction,
        window: &'a ActiveWindowInfo,
        display: Option<&'a str>,
    ) -> EngineFuture<'a, Result<DesktopBackendOutput>>;
}

/// Default [`DesktopBackend`] invoking the `computer-use-linux` binary with `env_clear()`.
#[derive(Debug, Clone)]
pub struct CliDesktopBackend {
    binary: PathBuf,
    timeout_ms: u64,
}

impl Default for CliDesktopBackend {
    fn default() -> Self {
        Self::new()
    }
}

impl CliDesktopBackend {
    pub fn new() -> Self {
        Self {
            binary: PathBuf::from("computer-use-linux"),
            timeout_ms: DEFAULT_BACKEND_TIMEOUT_MS,
        }
    }

    pub fn with_binary(binary: impl Into<PathBuf>) -> Self {
        Self {
            binary: binary.into(),
            timeout_ms: DEFAULT_BACKEND_TIMEOUT_MS,
        }
    }

    pub fn with_timeout_ms(mut self, timeout_ms: u64) -> Self {
        self.timeout_ms = timeout_ms;
        self
    }

    fn build_args(action: &DesktopAction, display: Option<&str>) -> Vec<String> {
        let mut args = Vec::new();
        if let Some(disp) = display.map(str::trim).filter(|s| !s.is_empty()) {
            args.push("--display".to_string());
            args.push(disp.to_string());
        }
        match action {
            DesktopAction::SnapshotTree { max_depth } => {
                args.push("snapshot-tree".to_string());
                if let Some(depth) = max_depth {
                    args.push("--max-depth".to_string());
                    args.push(depth.to_string());
                }
            }
            DesktopAction::Click { x, y, button } => {
                args.push("click".to_string());
                args.push("--x".to_string());
                args.push(x.to_string());
                args.push("--y".to_string());
                args.push(y.to_string());
                if let Some(btn) = button {
                    args.push("--button".to_string());
                    args.push(btn.clone());
                }
            }
            DesktopAction::TypeText { text } => {
                args.push("type-text".to_string());
                args.push("--text".to_string());
                args.push(text.clone());
            }
            DesktopAction::KeyCombo { keys } => {
                args.push("key-combo".to_string());
                args.push("--keys".to_string());
                args.push(keys.clone());
            }
            DesktopAction::Screenshot => {
                args.push("screenshot".to_string());
            }
        }
        args
    }
}

impl DesktopBackend for CliDesktopBackend {
    fn execute_action<'a>(
        &'a self,
        action: &'a DesktopAction,
        _window: &'a ActiveWindowInfo,
        display: Option<&'a str>,
    ) -> EngineFuture<'a, Result<DesktopBackendOutput>> {
        Box::pin(async move {
            let args = Self::build_args(action, display);
            let mut cmd = Command::new(&self.binary);
            cmd.args(&args)
                .env_clear()
                .stdin(Stdio::null())
                .stdout(Stdio::piped())
                .stderr(Stdio::piped())
                .kill_on_drop(true);

            for key in ENV_ALLOWLIST {
                if let Some(val) = std::env::var_os(key) {
                    cmd.env(key, val);
                }
            }
            if let Some(disp) = display.map(str::trim).filter(|s| !s.is_empty()) {
                cmd.env("DISPLAY", disp);
            }

            let output =
                tokio::time::timeout(Duration::from_millis(self.timeout_ms), cmd.output())
                    .await
                    .map_err(|_| DesktopError::Backend {
                        backend: self.binary.display().to_string(),
                        message: format!("timed out after {} ms", self.timeout_ms),
                    })?
                    .map_err(|err| DesktopError::Backend {
                        backend: self.binary.display().to_string(),
                        message: format!("failed to spawn desktop backend: {err}"),
                    })?;

            let stdout = String::from_utf8_lossy(&output.stdout).into_owned();
            let stderr = String::from_utf8_lossy(&output.stderr).into_owned();
            let is_error = !output.status.success();
            let content = if is_error && !stderr.trim().is_empty() {
                if stdout.trim().is_empty() {
                    stderr
                } else {
                    format!("{stdout}\n{stderr}")
                }
            } else {
                stdout
            };

            Ok(DesktopBackendOutput {
                content,
                is_error,
                exit_code: output.status.code(),
            })
        })
    }
}

/// Fail-closed Linux desktop controller enforcing [`DesktopAllowlist`] window inspection
/// before every action and tagging all observations as [`TaintLevel::UntrustedExternal`].
pub struct DesktopController {
    allowlist: DesktopAllowlist,
    isolated_display: Option<String>,
    inspector: Arc<dyn WindowInspector>,
    backend: Arc<dyn DesktopBackend>,
}

impl DesktopController {
    pub fn new(
        allowlist: DesktopAllowlist,
        isolated_display: Option<String>,
        inspector: Arc<dyn WindowInspector>,
        backend: Arc<dyn DesktopBackend>,
    ) -> Self {
        Self {
            allowlist,
            isolated_display,
            inspector,
            backend,
        }
    }

    pub fn with_defaults(allowlist: DesktopAllowlist, isolated_display: Option<String>) -> Self {
        let inspector = Arc::new(XpropWindowInspector::new(isolated_display.clone()));
        let backend = Arc::new(CliDesktopBackend::new());
        Self::new(allowlist, isolated_display, inspector, backend)
    }

    pub fn allowlist(&self) -> &DesktopAllowlist {
        &self.allowlist
    }

    pub fn isolated_display(&self) -> Option<&str> {
        self.isolated_display.as_deref()
    }

    /// Inspects the active window and evaluates it against [`DesktopAllowlist`] in fail-closed mode.
    pub async fn evaluate_window(&self) -> DesktopCheckOutcome {
        let info = match self.inspector.inspect_active_window().await {
            Ok(info) => info,
            Err(err) => {
                return DesktopCheckOutcome::EscalateNow {
                    reason: err.to_string(),
                    window: None,
                    lane: AttentionLane::Now,
                };
            }
        };

        if let Some(reason) = extra_sensitive_window_reason(&info) {
            return DesktopCheckOutcome::Blocked {
                reason,
                window: Some(info),
            };
        }

        // Evaluate non-strict first to distinguish sensitive/explicitly-denied windows (`Blocked`)
        // from merely unlisted windows (`EscalateNow`).
        let non_strict = DesktopAllowlist {
            allowed_classes: self.allowlist.allowed_classes.clone(),
            denied_classes: self.allowlist.denied_classes.clone(),
            strict: false,
        };
        if let PolicyVerdict::Deny { reason } = non_strict.check(&info.wm_class) {
            return DesktopCheckOutcome::Blocked {
                reason,
                window: Some(info),
            };
        }

        if let PolicyVerdict::Deny { reason } = self.allowlist.check(&info.wm_class) {
            return DesktopCheckOutcome::EscalateNow {
                reason,
                window: Some(info),
                lane: AttentionLane::Now,
            };
        }

        // Reuse `DesktopAllowlist`'s exact matcher in strict mode to verify explicit allowlisting.
        let strict_only = DesktopAllowlist {
            allowed_classes: self.allowlist.allowed_classes.clone(),
            denied_classes: Vec::new(),
            strict: true,
        };
        let explicitly_allowed = strict_only.is_allowed(&info.wm_class);
        let on_isolated_display = self
            .isolated_display
            .as_deref()
            .is_some_and(|disp| info.display.as_deref() == Some(disp));

        if explicitly_allowed || on_isolated_display {
            DesktopCheckOutcome::Allowed(info)
        } else {
            DesktopCheckOutcome::EscalateNow {
                reason: format!(
                    "desktop window class '{}' (title '{}') is not explicitly allowlisted",
                    info.wm_class, info.title
                ),
                window: Some(info),
                lane: AttentionLane::Now,
            }
        }
    }

    /// Evaluates the active window gate and executes `action` only when [`DesktopCheckOutcome::Allowed`].
    pub async fn execute_action(&self, action: DesktopAction) -> Result<RawToolOutput> {
        action.validate()?;

        let info = match self.evaluate_window().await {
            DesktopCheckOutcome::Allowed(info) => info,
            DesktopCheckOutcome::Blocked { reason, window } => {
                let win_label = window
                    .map(|w| w.wm_class)
                    .unwrap_or_else(|| "unknown".to_string());
                return Err(DesktopError::Blocked {
                    window: win_label,
                    reason,
                });
            }
            DesktopCheckOutcome::EscalateNow { reason, lane, .. } => {
                return Err(DesktopError::Escalated { lane, reason });
            }
        };

        let target_display = self
            .isolated_display
            .as_deref()
            .or(info.display.as_deref());
        let output = self
            .backend
            .execute_action(&action, &info, target_display)
            .await?;

        Ok(RawToolOutput {
            content: output.content,
            is_error: output.is_error,
            exit_code: output.exit_code,
            taint: TaintLevel::UntrustedExternal,
            notices: Vec::new(),
            baseline_full: None,
            model_text: None,
            explicit_request: false,
            changed_files: Vec::new(),
        })
    }

    /// Returns a [`DeferredToolSpec`] registering `desktop:computer_use` under
    /// [`ActionCategory::DesktopInput`] and [`TaintLevel::UntrustedExternal`].
    pub fn deferred_tool_spec(self: Arc<Self>) -> DeferredToolSpec {
        let def = ToolDef {
            name: "computer_use".to_string(),
            description: "Inspect or interact with an allowlisted Linux desktop window (snapshot_tree, click, type_text, key_combo, screenshot).".to_string(),
            input_schema: json!({
                "type": "object",
                "properties": {
                    "action": {
                        "type": "string",
                        "enum": ["snapshot_tree", "click", "type_text", "key_combo", "screenshot"]
                    },
                    "max_depth": { "type": "integer", "minimum": 1 },
                    "x": { "type": "integer" },
                    "y": { "type": "integer" },
                    "button": { "type": "string" },
                    "text": { "type": "string" },
                    "keys": { "type": "string" }
                },
                "required": ["action"]
            }),
        };
        let executor: Arc<dyn ToolExecutor> = self;
        DeferredToolSpec::new("desktop", def, ActionCategory::DesktopInput, executor)
            .with_default_taint(TaintLevel::UntrustedExternal)
    }
}

impl ToolExecutor for DesktopController {
    fn execute<'a>(
        &'a self,
        tool_name: &'a str,
        args: Value,
        _ctx: &'a ToolExecutionContext,
    ) -> EngineFuture<'a, crate::engine::Result<RawToolOutput>> {
        Box::pin(async move {
            let action: DesktopAction =
                serde_json::from_value(args).map_err(|err| EngineError::Tool {
                    tool: tool_name.to_string(),
                    message: format!("invalid desktop action payload: {err}"),
                })?;

            let mut out = self
                .execute_action(action)
                .await
                .map_err(|err| EngineError::Tool {
                    tool: tool_name.to_string(),
                    message: err.to_string(),
                })?;
            out.taint = TaintLevel::UntrustedExternal;
            Ok(out)
        })
    }
}

fn extra_sensitive_window_reason(info: &ActiveWindowInfo) -> Option<String> {
    let class_lower = info.wm_class.trim().to_ascii_lowercase();
    for fragment in EXTRA_SENSITIVE_WINDOW_FRAGMENTS {
        if class_lower.contains(fragment) {
            return Some(format!(
                "desktop window class '{}' ({fragment}) is unconditionally blocked",
                info.wm_class
            ));
        }
    }

    let title_lower = info.title.trim().to_ascii_lowercase();
    if (title_lower.starts_with("root@") || title_lower.contains("sudo "))
        && (class_lower.contains("term")
            || class_lower.contains("console")
            || class_lower.contains("shell"))
    {
        return Some(format!(
            "root/elevated terminal window '{}' ('{}') is unconditionally blocked",
            info.wm_class, info.title
        ));
    }

    None
}

#[cfg(test)]
mod tests {
    use super::*;
    use agd_core::policy::Principal;
    use std::sync::atomic::{AtomicUsize, Ordering};

    struct RecordingBackend {
        calls: AtomicUsize,
        response: DesktopBackendOutput,
    }

    impl RecordingBackend {
        fn new(content: &str) -> Self {
            Self {
                calls: AtomicUsize::new(0),
                response: DesktopBackendOutput {
                    content: content.to_string(),
                    is_error: false,
                    exit_code: Some(0),
                },
            }
        }

        fn call_count(&self) -> usize {
            self.calls.load(Ordering::SeqCst)
        }
    }

    impl DesktopBackend for RecordingBackend {
        fn execute_action<'a>(
            &'a self,
            _action: &'a DesktopAction,
            _window: &'a ActiveWindowInfo,
            _display: Option<&'a str>,
        ) -> EngineFuture<'a, Result<DesktopBackendOutput>> {
            Box::pin(async move {
                self.calls.fetch_add(1, Ordering::SeqCst);
                Ok(self.response.clone())
            })
        }
    }

    fn test_ctx() -> ToolExecutionContext {
        ToolExecutionContext {
            principal: Principal::Continuum,
            taint: TaintLevel::TrustedUser,
            sandbox: None,
            tool_call_id: "call_desktop_1".to_string(),
            approval: None,
        }
    }

    #[tokio::test]
    async fn blocked_sensitive_windows_never_invoke_backend() {
        for class in [
            "keepassxc",
            "1password",
            "polkit-gnome-authentication-agent-1",
        ] {
            let backend = Arc::new(RecordingBackend::new("should not run"));
            let inspector = Arc::new(StaticWindowInspector::fixed(ActiveWindowInfo {
                wm_class: class.to_string(),
                title: "Unlock Vault".to_string(),
                pid: Some(4242),
                display: Some(":0".to_string()),
            }));
            let controller = DesktopController::new(
                DesktopAllowlist::default(),
                None,
                inspector,
                Arc::clone(&backend) as Arc<dyn DesktopBackend>,
            );

            let outcome = controller.evaluate_window().await;
            assert!(
                matches!(outcome, DesktopCheckOutcome::Blocked { .. }),
                "{class} must be Blocked, got {outcome:?}"
            );

            let err = controller
                .execute_action(DesktopAction::SnapshotTree { max_depth: Some(3) })
                .await
                .expect_err("sensitive window must fail closed");
            assert!(matches!(err, DesktopError::Blocked { .. }));
            assert_eq!(backend.call_count(), 0);
        }
    }

    #[tokio::test]
    async fn unlisted_window_or_unknown_window_escalates_without_invoking_backend() {
        let backend = Arc::new(RecordingBackend::new("should not run"));

        // 1. Unlisted window class (even when strict=false on DesktopAllowlist)
        let unlisted_inspector = Arc::new(StaticWindowInspector::fixed(ActiveWindowInfo {
            wm_class: "org.gnome.TextEditor".to_string(),
            title: "notes.txt".to_string(),
            pid: Some(1234),
            display: Some(":0".to_string()),
        }));
        let controller = DesktopController::new(
            DesktopAllowlist::default(),
            None,
            unlisted_inspector,
            Arc::clone(&backend) as Arc<dyn DesktopBackend>,
        );
        let outcome = controller.evaluate_window().await;
        assert!(matches!(
            outcome,
            DesktopCheckOutcome::EscalateNow {
                lane: AttentionLane::Now,
                ..
            }
        ));
        let err = controller
            .execute_action(DesktopAction::Screenshot)
            .await
            .expect_err("unlisted window must escalate");
        assert!(matches!(
            err,
            DesktopError::Escalated {
                lane: AttentionLane::Now,
                ..
            }
        ));
        assert_eq!(backend.call_count(), 0);

        // 2. WindowUnknown from inspector
        let unknown_inspector = Arc::new(StaticWindowInspector::unknown("no active window"));
        let unknown_controller = DesktopController::new(
            DesktopAllowlist::with_allowed(["org.gnome.Calculator"]),
            None,
            unknown_inspector,
            Arc::clone(&backend) as Arc<dyn DesktopBackend>,
        );
        let unknown_outcome = unknown_controller.evaluate_window().await;
        assert!(matches!(
            unknown_outcome,
            DesktopCheckOutcome::EscalateNow {
                lane: AttentionLane::Now,
                window: None,
                ..
            }
        ));
        let unknown_err = unknown_controller
            .execute_action(DesktopAction::Click {
                x: 10,
                y: 20,
                button: None,
            })
            .await
            .expect_err("unknown window must escalate");
        assert!(matches!(
            unknown_err,
            DesktopError::Escalated {
                lane: AttentionLane::Now,
                ..
            }
        ));
        assert_eq!(backend.call_count(), 0);
    }

    #[tokio::test]
    async fn allowlisted_window_executes_backend_and_tags_untrusted_external() {
        let backend = Arc::new(RecordingBackend::new(r#"{"nodes":[{"role":"push button"}]}"#));
        let inspector = Arc::new(StaticWindowInspector::fixed(ActiveWindowInfo {
            wm_class: "org.gnome.Calculator".to_string(),
            title: "Calculator".to_string(),
            pid: Some(9001),
            display: Some(":99".to_string()),
        }));
        let controller = Arc::new(DesktopController::new(
            DesktopAllowlist::with_allowed(["org.gnome.Calculator"]),
            Some(":99".to_string()),
            inspector,
            Arc::clone(&backend) as Arc<dyn DesktopBackend>,
        ));

        let spec = Arc::clone(&controller).deferred_tool_spec();
        assert_eq!(spec.server_id, "desktop");
        assert_eq!(spec.def.name, "computer_use");
        assert_eq!(spec.category, ActionCategory::DesktopInput);
        assert_eq!(spec.default_taint, TaintLevel::UntrustedExternal);

        let ctx = test_ctx();
        let output = controller
            .execute(
                "computer_use",
                json!({ "action": "snapshot_tree", "max_depth": 4 }),
                &ctx,
            )
            .await
            .expect("allowlisted window must execute");

        assert_eq!(backend.call_count(), 1);
        assert!(!output.is_error);
        assert_eq!(output.taint, TaintLevel::UntrustedExternal);
        assert!(output.content.contains("push button"));
    }

    #[test]
    fn xprop_output_parsers_handle_valid_and_missing_windows() {
        let id = parse_active_window_id("_NET_ACTIVE_WINDOW(WINDOW): window id # 0x2a00003\n")
            .expect("valid window id");
        assert_eq!(id, "0x2a00003");
        assert!(parse_active_window_id("_NET_ACTIVE_WINDOW(WINDOW): window id # 0x0").is_err());

        let info = parse_xprop_window_properties(
            "WM_CLASS(STRING) = \"gnome-calculator\", \"org.gnome.Calculator\"\n\
             _NET_WM_NAME(UTF8_STRING) = \"Calculator\"\n\
             _NET_WM_PID(CARDINAL) = 1337\n",
            Some(":99".to_string()),
        )
        .expect("valid properties");
        assert_eq!(info.wm_class, "org.gnome.Calculator");
        assert_eq!(info.title, "Calculator");
        assert_eq!(info.pid, Some(1337));
        assert_eq!(info.display, Some(":99".to_string()));
    }
}
