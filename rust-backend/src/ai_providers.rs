//! Ordered AI provider chain with fallback.
//!
//! Every LLM call in the bot (AI Decision, AI Risk Officer, Market Strategist,
//! News Impact Analyst) goes through [`complete`]. The chain is read from
//! `AI_PROVIDERS`, a comma-separated list tried in order until one returns
//! content:
//!
//! ```text
//! AI_PROVIDERS=claude_cli:claude-sonnet-5-5,codex_cli:gpt-6.3-astra,antigravity_cli,opencode_go
//! ```
//!
//! Each entry is `kind[:model]`:
//! - `opencode_go` — OpenCode Go HTTP API (`OPENCODE_GO_API_KEY`), with its own
//!   429 retry and fallback model. Skipped when the key is missing.
//! - `claude_cli` — `claude -p` (Claude Code CLI, the logged-in account).
//! - `codex_cli` — `codex exec` (Codex CLI, the logged-in account).
//! - `antigravity_cli` — `agy -p` (Antigravity CLI, the logged-in account).
//!
//! CLI providers run in an empty scratch directory with tools disabled or a
//! read-only sandbox, so the model only answers the prompt. A provider that
//! fails is skipped for `AI_PROVIDER_COOLDOWN_SECS` so a logged-out CLI does not
//! slow every call down. Unset `AI_PROVIDERS` keeps the old behaviour
//! (`opencode_go` only). No secret is ever logged.

use crate::signal_review::{
    post_opencode_chat_completion, resolve_review_settings, ReviewSettings,
};
use serde_json::Value;
use std::collections::HashMap;
use std::path::PathBuf;
use std::process::Stdio;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Mutex, OnceLock};
use std::time::{Duration, Instant};
use tokio::io::AsyncWriteExt;
use tokio::process::Command;
use tracing::{info, warn};

const DEFAULT_CHAIN: &str = "opencode_go";
const DEFAULT_CLI_TIMEOUT_SECS: u64 = 60;
const DEFAULT_CHAIN_BUDGET_SECS: u64 = 150;
const DEFAULT_COOLDOWN_SECS: u64 = 300;
const DEFAULT_CODEX_EFFORT: &str = "low";
/// Windows limits a whole command line to 32 767 chars; above this the
/// Antigravity prompt is written to a file instead of passed as an argument.
const MAX_ARG_PROMPT_CHARS: usize = 24_000;
#[cfg(windows)]
const CREATE_NO_WINDOW: u32 = 0x0800_0000;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum ProviderKind {
    OpenCodeGo,
    ClaudeCli,
    CodexCli,
    AntigravityCli,
}

impl ProviderKind {
    pub fn parse(value: &str) -> Option<Self> {
        match value.trim().to_ascii_lowercase().replace('-', "_").as_str() {
            "opencode_go" | "opencode" => Some(Self::OpenCodeGo),
            "claude_cli" | "claude" | "claude_code" | "claude_sdk" => Some(Self::ClaudeCli),
            "codex_cli" | "codex" | "codex_sdk" => Some(Self::CodexCli),
            "antigravity_cli" | "antigravity" | "agy" | "antigravity_sdk" => {
                Some(Self::AntigravityCli)
            }
            _ => None,
        }
    }

    pub fn as_str(self) -> &'static str {
        match self {
            Self::OpenCodeGo => "opencode_go",
            Self::ClaudeCli => "claude_cli",
            Self::CodexCli => "codex_cli",
            Self::AntigravityCli => "antigravity_cli",
        }
    }

    fn program_env(self) -> Option<(&'static str, &'static str)> {
        match self {
            Self::OpenCodeGo => None,
            Self::ClaudeCli => Some(("CLAUDE_CLI_PATH", "claude")),
            Self::CodexCli => Some(("CODEX_CLI_PATH", "codex")),
            Self::AntigravityCli => Some(("ANTIGRAVITY_CLI_PATH", "agy")),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ProviderSpec {
    pub kind: ProviderKind,
    pub model: Option<String>,
    /// Reasoning effort (`kind:model@effort`): low | medium | high | xhigh | max.
    pub effort: Option<String>,
}

/// Parse `AI_PROVIDERS`. Unknown entries are dropped with a warning; duplicates
/// (same kind and model) are kept once. Empty input means the default chain.
pub fn parse_provider_chain(raw: &str) -> Vec<ProviderSpec> {
    let source = if raw.trim().is_empty() {
        DEFAULT_CHAIN
    } else {
        raw
    };
    let mut chain: Vec<ProviderSpec> = Vec::new();
    for entry in source.split(',').map(str::trim).filter(|e| !e.is_empty()) {
        let (entry, effort_raw) = match entry.rsplit_once('@') {
            Some((head, effort)) => (head, Some(effort)),
            None => (entry, None),
        };
        let (kind_raw, model_raw) = match entry.split_once(':') {
            Some((kind, model)) => (kind, Some(model)),
            None => (entry, None),
        };
        let Some(kind) = ProviderKind::parse(kind_raw) else {
            warn!("⚠️ [AI Providers] Bỏ qua provider không hỗ trợ trong AI_PROVIDERS: {kind_raw}");
            continue;
        };
        let model = model_raw
            .map(str::trim)
            .filter(|m| !m.is_empty())
            .map(str::to_string);
        let effort = effort_raw
            .map(|e| e.trim().to_ascii_lowercase())
            .filter(|e| !e.is_empty());
        let spec = ProviderSpec {
            kind,
            model,
            effort,
        };
        if !chain.contains(&spec) {
            chain.push(spec);
        }
    }
    chain
}

#[derive(Clone)]
enum ResolvedProvider {
    OpenCodeGo(ReviewSettings),
    Cli {
        kind: ProviderKind,
        program: String,
        model: Option<String>,
        effort: Option<String>,
    },
}

impl ResolvedProvider {
    fn kind(&self) -> ProviderKind {
        match self {
            Self::OpenCodeGo(_) => ProviderKind::OpenCodeGo,
            Self::Cli { kind, .. } => *kind,
        }
    }

    fn label(&self) -> String {
        match self {
            Self::OpenCodeGo(settings) => format!("opencode_go:{}", settings.model),
            Self::Cli {
                kind,
                model,
                effort,
                ..
            } => {
                let mut label = kind.as_str().to_string();
                if let Some(model) = model {
                    label.push(':');
                    label.push_str(model);
                }
                if let Some(effort) = effort {
                    label.push('@');
                    label.push_str(effort);
                }
                label
            }
        }
    }
}

/// Resolved, ready-to-call provider chain.
#[derive(Clone)]
pub struct AiChain {
    providers: Vec<ResolvedProvider>,
    /// Per-call timeout that replaces `AI_CLI_TIMEOUT_SECS` / the chain budget
    /// (used by the benchmark, which runs one provider at a time).
    timeout_override: Option<Duration>,
}

impl AiChain {
    pub fn labels(&self) -> Vec<String> {
        self.providers.iter().map(ResolvedProvider::label).collect()
    }

    pub fn len(&self) -> usize {
        self.providers.len()
    }

    pub fn is_empty(&self) -> bool {
        self.providers.is_empty()
    }

    /// A chain holding only provider `index` (no fallback), with its own timeout.
    pub fn single(&self, index: usize, timeout: Duration) -> Option<AiChain> {
        self.providers.get(index).map(|provider| AiChain {
            providers: vec![provider.clone()],
            timeout_override: Some(timeout),
        })
    }
}

/// One successful completion.
#[derive(Debug, Clone)]
pub struct AiCompletion {
    pub content: String,
    /// `opencode_go`, `claude_cli`, `codex_cli` or `antigravity_cli`.
    pub provider: String,
    /// Model actually used, or `default` when the CLI picked its own.
    pub model: String,
}

fn env_secs(name: &str, default: u64) -> u64 {
    std::env::var(name)
        .ok()
        .and_then(|v| v.trim().parse::<u64>().ok())
        .filter(|v| *v > 0)
        .unwrap_or(default)
}

/// Build the chain from the process environment. Returns `None` when no
/// provider is usable (e.g. only `opencode_go` and no key), which callers
/// already treat as "AI unavailable".
pub fn resolve_ai_chain() -> Option<AiChain> {
    let specs = parse_provider_chain(&std::env::var("AI_PROVIDERS").unwrap_or_default());
    let mut providers = Vec::new();
    for spec in specs {
        match spec.kind {
            ProviderKind::OpenCodeGo => {
                let model = spec
                    .model
                    .clone()
                    .unwrap_or_else(|| std::env::var("AI_SIGNAL_REVIEW_MODEL").unwrap_or_default());
                if let Some(settings) = resolve_review_settings(
                    &std::env::var("OPENCODE_GO_API_KEY").unwrap_or_default(),
                    &std::env::var("OPENCODE_GO_BASE_URL").unwrap_or_default(),
                    &model,
                ) {
                    providers.push(ResolvedProvider::OpenCodeGo(settings));
                }
            }
            kind => {
                let (env_name, default_program) =
                    kind.program_env().expect("CLI providers have a program");
                let program = std::env::var(env_name)
                    .ok()
                    .map(|v| v.trim().to_string())
                    .filter(|v| !v.is_empty())
                    .unwrap_or_else(|| default_program.to_string());
                providers.push(ResolvedProvider::Cli {
                    kind,
                    program,
                    model: spec.model,
                    effort: spec.effort,
                });
            }
        }
    }
    if providers.is_empty() {
        None
    } else {
        Some(AiChain {
            providers,
            timeout_override: None,
        })
    }
}

/// Short human summary for startup logs and the AI status endpoint.
pub fn describe_ai_chain() -> String {
    match resolve_ai_chain() {
        Some(chain) => chain.labels().join(" → "),
        None => {
            "none (AI_PROVIDERS has no usable provider; OPENCODE_GO_API_KEY missing?)".to_string()
        }
    }
}

fn cooldowns() -> &'static Mutex<HashMap<String, Instant>> {
    static COOLDOWNS: OnceLock<Mutex<HashMap<String, Instant>>> = OnceLock::new();
    COOLDOWNS.get_or_init(|| Mutex::new(HashMap::new()))
}

fn in_cooldown(label: &str) -> bool {
    let map = cooldowns().lock().unwrap_or_else(|e| e.into_inner());
    map.get(label).is_some_and(|until| Instant::now() < *until)
}

fn mark_failed(label: &str) {
    let secs = env_secs("AI_PROVIDER_COOLDOWN_SECS", DEFAULT_COOLDOWN_SECS);
    let mut map = cooldowns().lock().unwrap_or_else(|e| e.into_inner());
    map.insert(
        label.to_string(),
        Instant::now() + Duration::from_secs(secs),
    );
}

fn mark_ok(label: &str) {
    let mut map = cooldowns().lock().unwrap_or_else(|e| e.into_inner());
    map.remove(label);
}

/// Try each provider in order until one returns content.
///
/// Providers in cooldown are skipped unless every provider is in cooldown, in
/// which case they are all tried anyway (better a slow answer than none). The
/// whole chain stops after `AI_CHAIN_BUDGET_SECS`.
pub async fn complete(
    chain: &AiChain,
    system_prompt: &str,
    prompt: &str,
    session_id: &str,
    temperature: f64,
    log_label: &str,
) -> Option<AiCompletion> {
    let started = Instant::now();
    let budget = chain.timeout_override.unwrap_or_else(|| {
        Duration::from_secs(env_secs("AI_CHAIN_BUDGET_SECS", DEFAULT_CHAIN_BUDGET_SECS))
    });
    let all_cooling = chain.providers.iter().all(|p| in_cooldown(&p.label()));

    for (index, provider) in chain.providers.iter().enumerate() {
        let label = provider.label();
        if !all_cooling && in_cooldown(&label) {
            continue;
        }
        let elapsed = started.elapsed();
        if elapsed >= budget {
            warn!(
                "⏱️ [{log_label}] Hết ngân sách {}s cho chuỗi AI — dừng trước {label}.",
                budget.as_secs()
            );
            break;
        }

        let result = match provider {
            ResolvedProvider::OpenCodeGo(settings) => post_opencode_chat_completion(
                settings,
                system_prompt,
                prompt,
                session_id,
                temperature,
                log_label,
            )
            .await
            .map(|(content, model)| AiCompletion {
                content,
                provider: ProviderKind::OpenCodeGo.as_str().to_string(),
                model,
            }),
            ResolvedProvider::Cli {
                kind,
                program,
                model,
                effort,
            } => {
                let timeout = chain
                    .timeout_override
                    .unwrap_or_else(|| {
                        Duration::from_secs(env_secs(
                            "AI_CLI_TIMEOUT_SECS",
                            DEFAULT_CLI_TIMEOUT_SECS,
                        ))
                    })
                    .min(budget.saturating_sub(elapsed));
                run_cli(
                    *kind,
                    program,
                    model.as_deref(),
                    effort.as_deref(),
                    system_prompt,
                    prompt,
                    timeout,
                    log_label,
                )
                .await
                .map(|content| AiCompletion {
                    content,
                    provider: kind.as_str().to_string(),
                    model: model.clone().unwrap_or_else(|| "default".to_string()),
                })
            }
        };

        match result {
            Some(completion) if !completion.content.trim().is_empty() => {
                mark_ok(&label);
                info!(
                    "🤖 [{log_label}] Trả lời từ {label} sau {:.1}s.",
                    started.elapsed().as_secs_f64()
                );
                return Some(completion);
            }
            _ => {
                mark_failed(&label);
                if let Some(next) = chain.providers.get(index + 1) {
                    warn!(
                        "🔁 [{log_label}] {label} không khả dụng — chuyển sang {}.",
                        next.label()
                    );
                } else if provider.kind() != ProviderKind::OpenCodeGo {
                    warn!(
                        "⚠️ [{log_label}] {label} không khả dụng và không còn provider dự phòng."
                    );
                }
            }
        }
    }
    None
}

fn scratch_dir() -> PathBuf {
    let dir = std::env::temp_dir().join("xauusd-bot-ai");
    let _ = std::fs::create_dir_all(&dir);
    dir
}

fn unique_name(prefix: &str, ext: &str) -> String {
    static COUNTER: AtomicU64 = AtomicU64::new(0);
    format!(
        "{prefix}-{}-{}.{ext}",
        std::process::id(),
        COUNTER.fetch_add(1, Ordering::Relaxed)
    )
}

fn combined_prompt(system_prompt: &str, prompt: &str) -> String {
    format!(
        "{system_prompt}\n\nDo not use any tools. Answer with the JSON object only.\n\n{prompt}"
    )
}

/// Build the argument list and stdin for a CLI provider. Returns
/// `(args, stdin, output_file, prompt_file)`; pure apart from naming files.
fn cli_invocation(
    kind: ProviderKind,
    model: Option<&str>,
    effort: Option<&str>,
    system_prompt: &str,
    prompt: &str,
    timeout: Duration,
    dir: &std::path::Path,
) -> (
    Vec<String>,
    Option<String>,
    Option<PathBuf>,
    Option<PathBuf>,
) {
    let mut args: Vec<String> = Vec::new();
    match kind {
        ProviderKind::ClaudeCli => {
            args.extend(
                [
                    "-p",
                    "--output-format",
                    "json",
                    "--tools",
                    "",
                    "--no-session-persistence",
                    "--strict-mcp-config",
                    "--setting-sources",
                    "",
                    "--system-prompt",
                ]
                .map(String::from),
            );
            args.push(system_prompt.to_string());
            if let Some(model) = model {
                args.push("--model".into());
                args.push(model.to_string());
            }
            if let Some(effort) = effort {
                args.push("--effort".into());
                args.push(effort.to_string());
            }
            (args, Some(prompt.to_string()), None, None)
        }
        ProviderKind::CodexCli => {
            let effort = effort.map(str::to_string).unwrap_or_else(|| {
                std::env::var("CODEX_CLI_REASONING_EFFORT")
                    .ok()
                    .map(|v| v.trim().to_string())
                    .filter(|v| !v.is_empty())
                    .unwrap_or_else(|| DEFAULT_CODEX_EFFORT.to_string())
            });
            let out = dir.join(unique_name("codex", "txt"));
            args.extend(
                [
                    "exec",
                    "--skip-git-repo-check",
                    "--ephemeral",
                    "-s",
                    "read-only",
                    "-c",
                ]
                .map(String::from),
            );
            args.push(format!("model_reasoning_effort={effort}"));
            if let Some(model) = model {
                args.push("-m".into());
                args.push(model.to_string());
            }
            args.push("-o".into());
            args.push(out.to_string_lossy().into_owned());
            args.push("-".into());
            (
                args,
                Some(combined_prompt(system_prompt, prompt)),
                Some(out),
                None,
            )
        }
        ProviderKind::AntigravityCli => {
            let full = combined_prompt(system_prompt, prompt);
            let mut prompt_file = None;
            let arg_prompt = if full.chars().count() > MAX_ARG_PROMPT_CHARS {
                let path = dir.join(unique_name("agy-prompt", "md"));
                let short = format!(
                    "Read the file {} and follow its instructions exactly. Output only the JSON object it asks for.",
                    path.to_string_lossy()
                );
                prompt_file = Some((path, full));
                short
            } else {
                full
            };
            args.push(format!("-p={arg_prompt}"));
            args.push("--output-format".into());
            args.push("json".into());
            args.push("--print-timeout".into());
            args.push(format!("{}s", timeout.as_secs().max(5)));
            if let Some(model) = model {
                args.push("--model".into());
                args.push(model.to_string());
            }
            if let Some(effort) = effort {
                args.push("--effort".into());
                args.push(effort.to_string());
            }
            match prompt_file {
                Some((path, body)) => {
                    let _ = std::fs::write(&path, body);
                    (args, None, None, Some(path))
                }
                None => (args, None, None, None),
            }
        }
        ProviderKind::OpenCodeGo => unreachable!("OpenCode Go is not a CLI provider"),
    }
}

/// Extract the model answer from a CLI's stdout (or output file).
fn parse_cli_output(
    kind: ProviderKind,
    stdout: &str,
    out_file: Option<&str>,
) -> Result<String, String> {
    match kind {
        ProviderKind::ClaudeCli => {
            let value: Value = serde_json::from_str(stdout.trim())
                .map_err(|e| format!("stdout không phải JSON ({e})"))?;
            if value["is_error"].as_bool().unwrap_or(false) {
                return Err(format!(
                    "is_error=true ({})",
                    value["result"]
                        .as_str()
                        .unwrap_or("no detail")
                        .chars()
                        .take(200)
                        .collect::<String>()
                ));
            }
            value["result"]
                .as_str()
                .map(str::to_string)
                .ok_or_else(|| "thiếu trường result".to_string())
        }
        ProviderKind::CodexCli => out_file
            .map(str::to_string)
            .filter(|s| !s.trim().is_empty())
            .ok_or_else(|| "không có câu trả lời cuối (-o file trống)".to_string()),
        ProviderKind::AntigravityCli => {
            let value: Value = serde_json::from_str(stdout.trim())
                .map_err(|e| format!("stdout không phải JSON ({e})"))?;
            if value["status"].as_str() != Some("SUCCESS") {
                return Err(format!(
                    "status={} {}",
                    value["status"].as_str().unwrap_or("?"),
                    value["error"]
                        .as_str()
                        .unwrap_or("")
                        .chars()
                        .take(200)
                        .collect::<String>()
                ));
            }
            value["response"]
                .as_str()
                .map(str::to_string)
                .ok_or_else(|| "thiếu trường response".to_string())
        }
        ProviderKind::OpenCodeGo => Err("not a CLI provider".to_string()),
    }
}

#[allow(clippy::too_many_arguments)]
async fn run_cli(
    kind: ProviderKind,
    program: &str,
    model: Option<&str>,
    effort: Option<&str>,
    system_prompt: &str,
    prompt: &str,
    timeout: Duration,
    log_label: &str,
) -> Option<String> {
    let dir = scratch_dir();
    let (args, stdin_body, out_file, prompt_file) =
        cli_invocation(kind, model, effort, system_prompt, prompt, timeout, &dir);

    let mut command = Command::new(program);
    command
        .args(&args)
        .current_dir(&dir)
        .stdin(if stdin_body.is_some() {
            Stdio::piped()
        } else {
            Stdio::null()
        })
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .kill_on_drop(true);
    #[cfg(windows)]
    command.creation_flags(CREATE_NO_WINDOW);

    let cleanup = |out: &Option<PathBuf>, pf: &Option<PathBuf>| {
        for path in [out, pf].into_iter().flatten() {
            let _ = std::fs::remove_file(path);
        }
    };

    let mut child = match command.spawn() {
        Ok(child) => child,
        Err(err) => {
            warn!(
                "⚠️ [{log_label}] Không chạy được {} ({program}): {err}",
                kind.as_str()
            );
            cleanup(&out_file, &prompt_file);
            return None;
        }
    };

    if let (Some(body), Some(mut stdin)) = (stdin_body, child.stdin.take()) {
        // Write on a separate task: the OS pipe buffer is small and the child
        // may not read stdin until it has started up.
        tokio::spawn(async move {
            let _ = stdin.write_all(body.as_bytes()).await;
            let _ = stdin.shutdown().await;
        });
    }

    let output = match tokio::time::timeout(timeout, child.wait_with_output()).await {
        Ok(Ok(output)) => output,
        Ok(Err(err)) => {
            warn!(
                "⚠️ [{log_label}] {} lỗi khi chờ kết quả: {err}",
                kind.as_str()
            );
            cleanup(&out_file, &prompt_file);
            return None;
        }
        Err(_) => {
            warn!(
                "⏱️ [{log_label}] {} quá {}s — huỷ.",
                kind.as_str(),
                timeout.as_secs()
            );
            cleanup(&out_file, &prompt_file);
            return None;
        }
    };

    let stdout = String::from_utf8_lossy(&output.stdout);
    let out_text = out_file
        .as_ref()
        .and_then(|path| std::fs::read_to_string(path).ok());
    cleanup(&out_file, &prompt_file);

    if !output.status.success() {
        let stderr: String = String::from_utf8_lossy(&output.stderr)
            .chars()
            .rev()
            .take(300)
            .collect::<Vec<_>>()
            .into_iter()
            .rev()
            .collect();
        warn!(
            "⚠️ [{log_label}] {} thoát mã {:?}: {}",
            kind.as_str(),
            output.status.code(),
            stderr.trim()
        );
        return None;
    }

    match parse_cli_output(kind, &stdout, out_text.as_deref()) {
        Ok(content) => Some(content),
        Err(reason) => {
            warn!(
                "⚠️ [{log_label}] {} trả kết quả không dùng được: {reason}",
                kind.as_str()
            );
            None
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn spec(kind: ProviderKind, model: Option<&str>, effort: Option<&str>) -> ProviderSpec {
        ProviderSpec {
            kind,
            model: model.map(str::to_string),
            effort: effort.map(str::to_string),
        }
    }

    #[test]
    fn parses_chain_with_models_aliases_and_duplicates() {
        let chain = parse_provider_chain(
            " claude:claude-sonnet-5-5, codex_cli:gpt-6.3-astra ,agy, bogus, opencode_go, claude:claude-sonnet-5-5 ",
        );
        assert_eq!(
            chain,
            vec![
                spec(ProviderKind::ClaudeCli, Some("claude-sonnet-5-5"), None),
                spec(ProviderKind::CodexCli, Some("gpt-6.3-astra"), None),
                spec(ProviderKind::AntigravityCli, None, None),
                spec(ProviderKind::OpenCodeGo, None, None),
            ]
        );
    }

    #[test]
    fn parses_reasoning_effort_suffix() {
        let chain = parse_provider_chain(
            "codex_cli:gpt-6.3-astra@Medium, claude_cli:claude-opus-5-5@high, antigravity_cli@low, claude_cli:claude-opus-5-5",
        );
        assert_eq!(
            chain,
            vec![
                spec(
                    ProviderKind::CodexCli,
                    Some("gpt-6.3-astra"),
                    Some("medium")
                ),
                spec(
                    ProviderKind::ClaudeCli,
                    Some("claude-opus-5-5"),
                    Some("high")
                ),
                spec(ProviderKind::AntigravityCli, None, Some("low")),
                spec(ProviderKind::ClaudeCli, Some("claude-opus-5-5"), None),
            ]
        );
    }

    #[test]
    fn empty_chain_defaults_to_opencode_go() {
        assert_eq!(
            parse_provider_chain("  "),
            vec![spec(ProviderKind::OpenCodeGo, None, None)]
        );
    }

    #[test]
    fn sdk_aliases_map_to_cli_providers() {
        assert_eq!(
            ProviderKind::parse("Claude-SDK"),
            Some(ProviderKind::ClaudeCli)
        );
        assert_eq!(
            ProviderKind::parse("codex_sdk"),
            Some(ProviderKind::CodexCli)
        );
        assert_eq!(
            ProviderKind::parse("antigravity_sdk"),
            Some(ProviderKind::AntigravityCli)
        );
        assert_eq!(ProviderKind::parse("gpt"), None);
    }

    #[test]
    fn claude_invocation_disables_tools_and_reads_stdin() {
        let dir = std::env::temp_dir();
        let (args, stdin, out, pf) = cli_invocation(
            ProviderKind::ClaudeCli,
            Some("claude-sonnet-5-5"),
            Some("high"),
            "SYS",
            "PROMPT",
            Duration::from_secs(60),
            &dir,
        );
        assert_eq!(stdin.as_deref(), Some("PROMPT"));
        assert!(out.is_none() && pf.is_none());
        let tools = args.iter().position(|a| a == "--tools").unwrap();
        assert_eq!(args[tools + 1], "");
        let sys = args.iter().position(|a| a == "--system-prompt").unwrap();
        assert_eq!(args[sys + 1], "SYS");
        assert!(args
            .windows(2)
            .any(|w| w[0] == "--model" && w[1] == "claude-sonnet-5-5"));
        assert!(args
            .windows(2)
            .any(|w| w[0] == "--effort" && w[1] == "high"));
    }

    #[test]
    fn codex_invocation_is_read_only_and_writes_last_message() {
        let dir = std::env::temp_dir();
        let (args, stdin, out, _) = cli_invocation(
            ProviderKind::CodexCli,
            None,
            None,
            "SYS",
            "PROMPT",
            Duration::from_secs(60),
            &dir,
        );
        assert!(args.windows(2).any(|w| w[0] == "-s" && w[1] == "read-only"));
        assert!(args.contains(&"--ephemeral".to_string()));
        assert!(!args.contains(&"-m".to_string()));
        assert_eq!(args.last().map(String::as_str), Some("-"));
        let out = out.expect("codex writes -o file");
        assert!(args.contains(&out.to_string_lossy().into_owned()));
        let stdin = stdin.unwrap();
        assert!(stdin.starts_with("SYS") && stdin.ends_with("PROMPT"));
    }

    #[test]
    fn antigravity_long_prompt_goes_to_a_file() {
        let dir = std::env::temp_dir();
        let long = "x".repeat(MAX_ARG_PROMPT_CHARS + 10);
        let (args, stdin, _, pf) = cli_invocation(
            ProviderKind::AntigravityCli,
            Some("gemini-4-neon-medium"),
            None,
            "SYS",
            &long,
            Duration::from_secs(45),
            &dir,
        );
        assert!(stdin.is_none());
        let pf = pf.expect("prompt file");
        assert!(args[0].starts_with("-p=Read the file"));
        assert!(args
            .windows(2)
            .any(|w| w[0] == "--print-timeout" && w[1] == "45s"));
        assert!(std::fs::read_to_string(&pf).unwrap().ends_with(&long));
        let _ = std::fs::remove_file(pf);

        let (short_args, _, _, short_pf) = cli_invocation(
            ProviderKind::AntigravityCli,
            None,
            None,
            "SYS",
            "PROMPT",
            Duration::from_secs(45),
            &dir,
        );
        assert!(short_pf.is_none());
        assert!(short_args[0].starts_with("-p=SYS") && short_args[0].ends_with("PROMPT"));
    }

    #[test]
    fn parses_cli_outputs() {
        let claude = r#"{"type":"result","is_error":false,"result":"{\"action\":\"STANDBY\"}"}"#;
        assert_eq!(
            parse_cli_output(ProviderKind::ClaudeCli, claude, None).unwrap(),
            r#"{"action":"STANDBY"}"#
        );
        let claude_err = r#"{"is_error":true,"result":"Not logged in"}"#;
        assert!(parse_cli_output(ProviderKind::ClaudeCli, claude_err, None).is_err());

        assert_eq!(
            parse_cli_output(ProviderKind::CodexCli, "noise", Some("{\"a\":1}")).unwrap(),
            "{\"a\":1}"
        );
        assert!(parse_cli_output(ProviderKind::CodexCli, "", Some("  ")).is_err());

        let agy = r#"{"status":"SUCCESS","response":"{\"ok\":true}\n"}"#;
        assert_eq!(
            parse_cli_output(ProviderKind::AntigravityCli, agy, None).unwrap(),
            "{\"ok\":true}\n"
        );
        let agy_err = r#"{"status":"ERROR","response":"","error":"quota"}"#;
        assert!(parse_cli_output(ProviderKind::AntigravityCli, agy_err, None).is_err());
    }

    /// Live check against the real CLIs: `AI_PROVIDERS=... cargo test --lib
    /// ai_providers::tests::live_chain -- --ignored --nocapture`.
    #[tokio::test]
    #[ignore]
    async fn live_chain() {
        let chain = resolve_ai_chain().expect("AI_PROVIDERS has a usable provider");
        println!("chain: {:?}", chain.labels());
        let completion = complete(
            &chain,
            "You are a JSON API.",
            r#"Return exactly {"action":"STANDBY","confidence_score":0.5}"#,
            "live-test",
            0.2,
            "Live Test",
        )
        .await
        .expect("some provider answered");
        println!(
            "provider={} model={} content={}",
            completion.provider,
            completion.model,
            completion.content.trim()
        );
        let json = crate::signal_review::normalize_json_content(&completion.content);
        let value: Value = serde_json::from_str(json).expect("JSON answer");
        assert_eq!(value["action"], "STANDBY");
    }

    #[test]
    fn cooldown_skips_until_success() {
        let label = "test_provider_cooldown";
        assert!(!in_cooldown(label));
        mark_failed(label);
        assert!(in_cooldown(label));
        mark_ok(label);
        assert!(!in_cooldown(label));
    }
}
