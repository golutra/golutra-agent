use golutra_agent_auth::{CredentialRef, OAuthFlow};
use golutra_agent_llm::{
    ProviderGenerationConfig, ProviderHeaderConfig, ProviderHeaderValue, ProviderProtocol,
    ProviderReasoningEffort,
};
use serde_json::Value;

pub use golutra_agent_protocol::{DebugProjection, RuntimeEvent, UserProjection};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TranscriptScrollAction {
    LineUp,
    LineDown,
    PageUp,
    PageDown,
    Top,
    Bottom,
}

/// Ratatui 0.28 stores paragraph scroll coordinates as `u16` and evaluates
/// `area.height + scroll.y` with `u16` arithmetic. Keep the scroll value below
/// that overflow boundary even when the logical transcript is much larger.
pub fn ratatui_vertical_scroll(offset: usize, viewport_height: u16) -> u16 {
    u16::try_from(offset)
        .unwrap_or(u16::MAX)
        .min(u16::MAX.saturating_sub(viewport_height))
}

#[cfg(test)]
mod geometry_tests {
    use super::ratatui_vertical_scroll;

    #[test]
    fn paragraph_scroll_stays_inside_ratatui_u16_boundary() {
        assert_eq!(ratatui_vertical_scroll(12, 24), 12);
        assert_eq!(ratatui_vertical_scroll(usize::MAX, 24), u16::MAX - 24);
        assert_eq!(ratatui_vertical_scroll(usize::MAX, u16::MAX), 0);
    }
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct PaneScrollState {
    pub offset_from_bottom: usize,
    pub row_count: usize,
    pub follow_tail: bool,
    pub unseen_rows: usize,
}

impl PaneScrollState {
    pub fn set_row_count(&mut self, row_count: usize) {
        if self.follow_tail {
            self.offset_from_bottom = 0;
        } else if row_count > self.row_count {
            let added = row_count.saturating_sub(self.row_count);
            self.offset_from_bottom = self.offset_from_bottom.saturating_add(added);
            self.unseen_rows = self.unseen_rows.saturating_add(added);
        }
        self.row_count = row_count;
        self.clamp(usize::MAX);
    }

    /// Add rows before the currently loaded window without treating them as new tail content.
    pub fn set_row_count_after_prepend(&mut self, row_count: usize) {
        if !self.follow_tail && row_count > self.row_count {
            self.offset_from_bottom = self
                .offset_from_bottom
                .saturating_add(row_count.saturating_sub(self.row_count));
        }
        self.row_count = row_count;
        self.clamp(usize::MAX);
    }

    pub fn reset(&mut self, row_count: usize) {
        self.offset_from_bottom = 0;
        self.row_count = row_count;
        self.follow_tail = true;
        self.unseen_rows = 0;
    }

    pub fn max_offset(&self, visible_rows: usize) -> usize {
        self.row_count.saturating_sub(visible_rows.max(1))
    }

    pub fn clamp(&mut self, visible_rows: usize) {
        let max = if visible_rows == usize::MAX {
            self.row_count.saturating_sub(1)
        } else {
            self.max_offset(visible_rows)
        };
        self.offset_from_bottom = self.offset_from_bottom.min(max);
        if self.offset_from_bottom == 0 {
            self.follow_tail = true;
            self.unseen_rows = 0;
        }
    }

    pub fn scroll(&mut self, action: TranscriptScrollAction, visible_rows: usize) {
        let page = visible_rows.max(1);
        match action {
            TranscriptScrollAction::LineUp => {
                self.offset_from_bottom = self.offset_from_bottom.saturating_add(1);
                self.follow_tail = false;
            }
            TranscriptScrollAction::LineDown => {
                self.offset_from_bottom = self.offset_from_bottom.saturating_sub(1);
            }
            TranscriptScrollAction::PageUp => {
                self.offset_from_bottom = self.offset_from_bottom.saturating_add(page);
                self.follow_tail = false;
            }
            TranscriptScrollAction::PageDown => {
                self.offset_from_bottom = self.offset_from_bottom.saturating_sub(page);
            }
            TranscriptScrollAction::Top => {
                self.offset_from_bottom = self.max_offset(visible_rows);
                self.follow_tail = false;
            }
            TranscriptScrollAction::Bottom => {
                self.offset_from_bottom = 0;
                self.follow_tail = true;
                self.unseen_rows = 0;
            }
        }
        self.clamp(visible_rows);
    }
}

#[must_use]
pub fn tui_boundary() -> &'static str {
    "projection-only terminal UI"
}

#[must_use]
pub fn render_user_projection(projection: &UserProjection) -> String {
    let steps = projection
        .visible_steps
        .iter()
        .map(|step| format!("{} [{}] {}", step.label, step.status, step.summary))
        .collect::<Vec<_>>()
        .join("\n");
    format!("status: {:?}\n{steps}", projection.status)
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct EventTimelineLine {
    pub sequence_no: u64,
    pub label: String,
    pub summary: String,
}

#[must_use]
pub fn event_timeline_lines(events: &[Value]) -> Vec<EventTimelineLine> {
    events
        .iter()
        .filter_map(|value| serde_json::from_value::<RuntimeEvent>(value.clone()).ok())
        .map(|event| EventTimelineLine {
            sequence_no: event.sequence_no,
            label: format!("{:?} / {:?}", event.event_type, event.source),
            summary: event
                .payload
                .get("summary")
                .and_then(Value::as_str)
                .unwrap_or("runtime event recorded")
                .to_owned(),
        })
        .collect()
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SlashDebugCommand {
    ToggleView,
    ToggleObservationDetail,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SlashCommand {
    Connect {
        target: Option<String>,
    },
    Help,
    WhatsNew,
    New,
    Auth(SlashAuthCommand),
    Resume {
        thread_id: Option<String>,
    },
    Export,
    Threads {
        limit: u32,
    },
    Retry {
        model: Option<String>,
    },
    Doctor {
        clean: bool,
    },
    Purge {
        thread_id: String,
    },
    Fork {
        thread_id: String,
        from_turn_id: Option<String>,
    },
    Status,
    Agents {
        action: String,
        target: Option<String>,
        task: Option<String>,
    },
    Plan,
    Tasks,
    Usage,
    Terminal {
        command: Option<String>,
    },
    Settings,
    Model {
        model: Option<String>,
    },
    Effort {
        effort: Option<ReasoningEffortSelection>,
    },
    Permissions {
        unrestricted: Option<bool>,
    },
    Debug(SlashDebugCommand),
    Takeover,
    Abort,
    Pause,
    Continue,
    Approve,
    Deny,
    Compact,
    Handoff {
        goal: Option<String>,
    },
    Queue,
    Attach {
        path: String,
    },
    Detach,
    Editor,
    Stash,
    Clear,
    Quit,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ReasoningEffortSelection {
    Default,
    Effort(ProviderReasoningEffort),
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SlashAuthCommand {
    Setup,
    ForgetActive,
    Status,
    Protocols,
    Mock,
    Use {
        profile: String,
        scope: AuthConfigScope,
    },
    Login(Box<OpenAiCompatibleLogin>),
    OAuthLogin(Box<OAuthLoginCommand>),
    Logout {
        profile: Option<String>,
    },
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AuthConfigScope {
    User,
    Workspace,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AuthCredentialStore {
    Disk,
    Environment,
    Ephemeral,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct OpenAiCompatibleLogin {
    pub profile: String,
    pub protocol: ProviderProtocol,
    pub base_url: String,
    pub model: String,
    pub api_key_env: String,
    pub api_key: Option<String>,
    pub credential_store: AuthCredentialStore,
    pub credential_ref: Option<CredentialRef>,
    pub generation_config: Option<ProviderGenerationConfig>,
    pub custom_headers: Vec<ProviderHeaderConfig>,
    pub scope: AuthConfigScope,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct OAuthLoginCommand {
    pub descriptor_path: String,
    pub flow: OAuthFlow,
    pub profile: String,
    pub protocol: ProviderProtocol,
    pub base_url: String,
    pub model: String,
    pub credential_store: AuthCredentialStore,
    pub no_open_browser: bool,
    pub generation_config: Option<ProviderGenerationConfig>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SlashInput {
    Prompt(String),
    Command(SlashCommand),
    Empty,
    Error(String),
}

#[derive(Debug, Clone, Copy)]
struct SlashCommandHint {
    command: &'static str,
    description: &'static str,
    selection: SlashCommandSelection,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum SlashCommandSelection {
    Execute,
    Fill,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SlashCommandCandidate {
    pub command: String,
    pub description: String,
    pub execute_on_select: bool,
}

const DEBUG_SWITCH_SLASH_HINT: SlashCommandHint = SlashCommandHint {
    command: "/debug switch",
    description: "toggle expanded or compact observations",
    selection: SlashCommandSelection::Execute,
};

const SEARCHABLE_SLASH_HINTS: &[SlashCommandHint] = &[
    SlashCommandHint {
        command: "/help",
        description: "open contextual keyboard reference",
        selection: SlashCommandSelection::Execute,
    },
    SlashCommandHint {
        command: "/whats-new",
        description: "show release notes for this version",
        selection: SlashCommandSelection::Execute,
    },
    SlashCommandHint {
        command: "/new",
        description: "start a new session",
        selection: SlashCommandSelection::Execute,
    },
    SlashCommandHint {
        command: "/resume",
        description: "open the full-screen session picker",
        selection: SlashCommandSelection::Execute,
    },
    SlashCommandHint {
        command: "/export",
        description: "export session history and runtime facts",
        selection: SlashCommandSelection::Execute,
    },
    SlashCommandHint {
        command: "/threads",
        description: "list threads",
        selection: SlashCommandSelection::Execute,
    },
    SlashCommandHint {
        command: "/retry",
        description: "rerun the last task in a fork with an optional model",
        selection: SlashCommandSelection::Fill,
    },
    SlashCommandHint {
        command: "/doctor",
        description: "inspect runtime and artifact storage",
        selection: SlashCommandSelection::Execute,
    },
    SlashCommandHint {
        command: "/purge",
        description: "privacy purge an inactive thread after confirmation",
        selection: SlashCommandSelection::Fill,
    },
    SlashCommandHint {
        command: "/fork",
        description: "fork a thread",
        selection: SlashCommandSelection::Fill,
    },
    SlashCommandHint {
        command: "/auth",
        description: "(alias: login) Connect an LLM provider",
        selection: SlashCommandSelection::Execute,
    },
    SlashCommandHint {
        command: "/connect",
        description: "connect the selected browser; /connect help for options",
        selection: SlashCommandSelection::Fill,
    },
    SlashCommandHint {
        command: "/logout",
        description: "clear current provider config and reconnect",
        selection: SlashCommandSelection::Execute,
    },
    SlashCommandHint {
        command: "/status",
        description: "show runtime status",
        selection: SlashCommandSelection::Execute,
    },
    SlashCommandHint {
        command: "/plan",
        description: "show execution and verification plan",
        selection: SlashCommandSelection::Execute,
    },
    SlashCommandHint {
        command: "/tasks",
        description: "show tasks and background activity",
        selection: SlashCommandSelection::Execute,
    },
    SlashCommandHint {
        command: "/agents",
        description: "list subagents; show, cancel, continue or open a child",
        selection: SlashCommandSelection::Execute,
    },
    SlashCommandHint {
        command: "/usage",
        description: "show token, context, cost and rate limits",
        selection: SlashCommandSelection::Execute,
    },
    SlashCommandHint {
        command: "/terminal",
        description: "open a shell or run one interactive command",
        selection: SlashCommandSelection::Execute,
    },
    SlashCommandHint {
        command: "/settings",
        description: "session model, effort and permissions",
        selection: SlashCommandSelection::Execute,
    },
    SlashCommandHint {
        command: "/model",
        description: "select the model",
        selection: SlashCommandSelection::Execute,
    },
    SlashCommandHint {
        command: "/effort",
        description: "set session reasoning effort",
        selection: SlashCommandSelection::Execute,
    },
    SlashCommandHint {
        command: "/permissions",
        description: "select guarded or unrestricted tools",
        selection: SlashCommandSelection::Execute,
    },
    SlashCommandHint {
        command: "/debug",
        description: "toggle debug view; use /debug switch for detail",
        selection: SlashCommandSelection::Execute,
    },
    DEBUG_SWITCH_SLASH_HINT,
    SlashCommandHint {
        command: "/takeover",
        description: "take control of active task",
        selection: SlashCommandSelection::Execute,
    },
    SlashCommandHint {
        command: "/abort",
        description: "abort active task",
        selection: SlashCommandSelection::Execute,
    },
    SlashCommandHint {
        command: "/pause",
        description: "pause active task",
        selection: SlashCommandSelection::Execute,
    },
    SlashCommandHint {
        command: "/continue",
        description: "resume paused task",
        selection: SlashCommandSelection::Execute,
    },
    SlashCommandHint {
        command: "/approve",
        description: "approve pending tool",
        selection: SlashCommandSelection::Execute,
    },
    SlashCommandHint {
        command: "/deny",
        description: "deny pending tool",
        selection: SlashCommandSelection::Execute,
    },
    SlashCommandHint {
        command: "/compact",
        description: "compact conversation history",
        selection: SlashCommandSelection::Execute,
    },
    SlashCommandHint {
        command: "/handoff",
        description: "prepare an editable handoff for a new session",
        selection: SlashCommandSelection::Execute,
    },
    SlashCommandHint {
        command: "/queue",
        description: "edit or cancel queued prompts",
        selection: SlashCommandSelection::Execute,
    },
    SlashCommandHint {
        command: "/attach",
        description: "attach a workspace file",
        selection: SlashCommandSelection::Fill,
    },
    SlashCommandHint {
        command: "/detach",
        description: "clear prompt attachments",
        selection: SlashCommandSelection::Execute,
    },
    SlashCommandHint {
        command: "/editor",
        description: "edit prompt in $VISUAL or $EDITOR",
        selection: SlashCommandSelection::Execute,
    },
    SlashCommandHint {
        command: "/stash",
        description: "stash or restore prompt",
        selection: SlashCommandSelection::Execute,
    },
    SlashCommandHint {
        command: "/clear",
        description: "clear local messages",
        selection: SlashCommandSelection::Execute,
    },
    SlashCommandHint {
        command: "/quit",
        description: "leave TUI",
        selection: SlashCommandSelection::Execute,
    },
];

const AUTH_SLASH_HINTS: &[SlashCommandHint] = &[
    SlashCommandHint {
        command: "/auth setup",
        description: "connect provider",
        selection: SlashCommandSelection::Execute,
    },
    SlashCommandHint {
        command: "/auth status",
        description: "show provider state",
        selection: SlashCommandSelection::Execute,
    },
    SlashCommandHint {
        command: "/auth protocols",
        description: "list protocols",
        selection: SlashCommandSelection::Execute,
    },
    SlashCommandHint {
        command: "/auth mock",
        description: "use mock provider",
        selection: SlashCommandSelection::Execute,
    },
    SlashCommandHint {
        command: "/auth login",
        description: "save API key profile",
        selection: SlashCommandSelection::Fill,
    },
    SlashCommandHint {
        command: "/auth oauth-login",
        description: "authorize with OAuth descriptor",
        selection: SlashCommandSelection::Fill,
    },
    SlashCommandHint {
        command: "/auth logout",
        description: "remove provider credential",
        selection: SlashCommandSelection::Fill,
    },
    SlashCommandHint {
        command: "/auth use",
        description: "activate profile",
        selection: SlashCommandSelection::Fill,
    },
];

const DEBUG_SLASH_HINTS: &[SlashCommandHint] = &[DEBUG_SWITCH_SLASH_HINT];

#[must_use]
pub fn slash_command_suggestions(input: &str) -> Vec<String> {
    slash_command_candidates(input)
        .into_iter()
        .map(|candidate| format!("{} - {}", candidate.command, candidate.description))
        .collect()
}

#[must_use]
pub fn slash_command_candidates(input: &str) -> Vec<SlashCommandCandidate> {
    let input = input.trim_start();
    if !input.starts_with('/') {
        return Vec::new();
    }

    let tokens = input.split_whitespace().collect::<Vec<_>>();
    let first_token = tokens.first().copied().unwrap_or("/");
    if first_token != "/" && !looks_like_slash_command_name(first_token) {
        return Vec::new();
    }
    if tokens.len() > 2 || (tokens.len() > 1 && input.ends_with(char::is_whitespace)) {
        return Vec::new();
    }
    let mut suggestions = if matches!(first_token, "/auth" | "/login")
        && (input.ends_with(char::is_whitespace) || tokens.len() > 1)
    {
        let action_prefix = if input.ends_with(char::is_whitespace) && tokens.len() == 1 {
            ""
        } else {
            tokens.get(1).copied().unwrap_or("")
        };
        matching_hints(AUTH_SLASH_HINTS, action_prefix, "/auth ")
    } else if first_token == "/debug" && (input.ends_with(char::is_whitespace) || tokens.len() > 1)
    {
        let action_prefix = if input.ends_with(char::is_whitespace) && tokens.len() == 1 {
            ""
        } else {
            tokens.get(1).copied().unwrap_or("")
        };
        matching_hints(DEBUG_SLASH_HINTS, action_prefix, "/debug ")
    } else if tokens.len() > 1 || input.ends_with(char::is_whitespace) {
        Vec::new()
    } else {
        matching_hints(SEARCHABLE_SLASH_HINTS, first_token, "")
    };

    if input == "/" {
        // 裸斜杠优先呈现日常入口，其余命令继续通过前缀筛选访问。
        let common = ["/help", "/model", "/resume", "/status", "/new"];
        suggestions.sort_by_key(|candidate| {
            common
                .iter()
                .position(|command| *command == candidate.command)
                .unwrap_or(usize::MAX)
        });
    }
    suggestions.into_iter().take(5).collect()
}

fn looks_like_slash_command_name(token: &str) -> bool {
    let Some(name) = token.strip_prefix('/') else {
        return false;
    };
    if name == "?" {
        return true;
    }
    let mut chars = name.chars();
    match chars.next() {
        Some(first) if first.is_ascii_alphabetic() => {}
        _ => return false,
    }
    chars.all(|ch| ch.is_ascii_alphanumeric() || ch == '-')
}

fn matching_hints(
    hints: &[SlashCommandHint],
    prefix: &str,
    auth_prefix_to_strip: &str,
) -> Vec<SlashCommandCandidate> {
    hints
        .iter()
        .filter(|hint| {
            let command = hint
                .command
                .strip_prefix(auth_prefix_to_strip)
                .unwrap_or(hint.command);
            command.starts_with(prefix) || (hint.command == "/auth" && "/login".starts_with(prefix))
        })
        .map(|hint| SlashCommandCandidate {
            command: hint.command.to_owned(),
            description: hint.description.to_owned(),
            execute_on_select: hint.selection == SlashCommandSelection::Execute,
        })
        .collect()
}

#[must_use]
pub fn parse_slash_input(input: &str) -> SlashInput {
    let trimmed = input.trim();
    if trimmed.is_empty() {
        return SlashInput::Empty;
    }
    if !trimmed.starts_with('/') {
        return SlashInput::Prompt(trimmed.to_owned());
    }
    let tokens = trimmed
        .split_whitespace()
        .map(ToOwned::to_owned)
        .collect::<Vec<_>>();
    let Some(command) = tokens.first().map(|value| value.as_str()) else {
        return SlashInput::Empty;
    };
    // 命令名只有 `/?`，或 `/` 加 ASCII 字母开头、后接字母数字和连字符。
    // 路径、扩展名、标点、下划线都不是命令，原样交给模型，避免再报 unknown slash command。
    if !looks_like_slash_command_name(command) {
        return SlashInput::Prompt(trimmed.to_owned());
    }
    match command {
        "/connect"
            if tokens.len() <= 2
                && tokens.get(1).is_none_or(|v| {
                    [
                        "auto", "help", "confirm-install-ego",
                        "ego",
                        "chrome",
                        "launch", "launch-chrome", "launch-ego",
                        "status", "details",
                        "install-ego",
                        "install-chrome",
                        "disconnect",
                        "cancel",
                    ]
                    .contains(&v.as_str())
                }) =>
        {
            SlashInput::Command(SlashCommand::Connect {
                target: tokens.get(1).cloned(),
            })
        }
        "/connect" => SlashInput::Error(
            "Use /connect [auto|ego|chrome|help|launch|launch-chrome|launch-ego|status|details|install-ego|confirm-install-ego|install-chrome|disconnect|cancel]".into(),
        ),
        "/help" | "/?" => SlashInput::Command(SlashCommand::Help),
        "/whats-new" => SlashInput::Command(SlashCommand::WhatsNew),
        "/new" => SlashInput::Command(SlashCommand::New),
        "/resume" => SlashInput::Command(SlashCommand::Resume {
            thread_id: tokens.get(1).cloned(),
        }),
        "/export" if tokens.len() == 1 => SlashInput::Command(SlashCommand::Export),
        "/export" => {
            SlashInput::Error("/export does not take arguments; select a session first".to_owned())
        }
        "/threads" | "/thread" => parse_threads_command(&tokens),
        "/retry" => parse_retry_command(&tokens),
        "/doctor" => parse_doctor_command(&tokens),
        "/purge" => parse_purge_command(&tokens),
        "/fork" => parse_fork_command(&tokens),
        "/auth" | "/login" => parse_auth_command(&tokens),
        "/logout" if tokens.len() == 1 => {
            SlashInput::Command(SlashCommand::Auth(SlashAuthCommand::ForgetActive))
        }
        "/logout" => SlashInput::Error("/logout does not take arguments".to_owned()),
        "/status" => SlashInput::Command(SlashCommand::Status),
        "/agents" => parse_agents_command(trimmed.strip_prefix("/agents").unwrap().trim()),
        "/plan" => SlashInput::Command(SlashCommand::Plan),
        "/tasks" => SlashInput::Command(SlashCommand::Tasks),
        "/usage" => SlashInput::Command(SlashCommand::Usage),
        "/terminal" => SlashInput::Command(SlashCommand::Terminal {
            command: (tokens.len() > 1).then(|| tokens[1..].join(" ")),
        }),
        "/settings" if tokens.len() == 1 => SlashInput::Command(SlashCommand::Settings),
        "/settings" => SlashInput::Error("/settings does not take arguments".to_owned()),
        "/model" => match tokens.as_slice() {
            [_] => SlashInput::Command(SlashCommand::Model { model: None }),
            [_, model] => SlashInput::Command(SlashCommand::Model {
                model: Some(model.clone()),
            }),
            _ => SlashInput::Error("/model syntax: /model [model-id]".to_owned()),
        },
        "/effort" => parse_effort_command(&tokens),
        "/permissions" | "/permission" => parse_permissions_command(&tokens),
        "/debug" => match tokens.as_slice() {
            [_] => SlashInput::Command(SlashCommand::Debug(SlashDebugCommand::ToggleView)),
            [_, action] if action == "switch" => SlashInput::Command(SlashCommand::Debug(
                SlashDebugCommand::ToggleObservationDetail,
            )),
            _ => SlashInput::Error("/debug syntax: /debug [switch]".to_owned()),
        },
        "/takeover" => SlashInput::Command(SlashCommand::Takeover),
        "/abort" => SlashInput::Command(SlashCommand::Abort),
        "/pause" => SlashInput::Command(SlashCommand::Pause),
        "/continue" => SlashInput::Command(SlashCommand::Continue),
        "/approve" => SlashInput::Command(SlashCommand::Approve),
        "/deny" => SlashInput::Command(SlashCommand::Deny),
        "/compact" => SlashInput::Command(SlashCommand::Compact),
        "/handoff" => SlashInput::Command(SlashCommand::Handoff {
            goal: trimmed
                .strip_prefix("/handoff")
                .map(str::trim)
                .filter(|goal| !goal.is_empty())
                .map(str::to_owned),
        }),
        "/queue" => SlashInput::Command(SlashCommand::Queue),
        "/attach" => match tokens.get(1..) {
            Some(path) if !path.is_empty() => SlashInput::Command(SlashCommand::Attach {
                path: path.join(" ").trim_matches(['\'', '"']).to_owned(),
            }),
            _ => SlashInput::Error("/attach requires a workspace file path".to_owned()),
        },
        "/paste-image" => SlashInput::Error(
            "clipboard images require a multimodal provider transport, which is not available"
                .to_owned(),
        ),
        "/detach" => SlashInput::Command(SlashCommand::Detach),
        "/editor" => SlashInput::Command(SlashCommand::Editor),
        "/stash" => SlashInput::Command(SlashCommand::Stash),
        "/clear" => SlashInput::Command(SlashCommand::Clear),
        "/quit" | "/exit" => SlashInput::Command(SlashCommand::Quit),
        other => SlashInput::Error(format!("unknown slash command `{other}`; try /help")),
    }
}

fn parse_agents_command(arguments: &str) -> SlashInput {
    if arguments.is_empty() {
        return SlashInput::Command(SlashCommand::Agents {
            action: "list".into(),
            target: None,
            task: None,
        });
    }
    let invalid = || {
        SlashInput::Error("Use /agents, /agents page <cursor>, /agents show|cancel|open <name>, or /agents continue <name> <task>; quote names containing spaces".into())
    };
    let Some((action, tail)) = arguments.split_once(char::is_whitespace) else {
        return invalid();
    };
    let tail = tail.trim_start();
    // Only the target is shell-quoted. Keep the task's quotes, apostrophes and
    // whitespace as user text; this never executes a shell command.
    let mut quote = None;
    let mut escaped = false;
    let mut end = tail.len();
    for (index, ch) in tail.char_indices() {
        if escaped {
            escaped = false;
            continue;
        }
        if ch == '\\' && quote != Some('\'') {
            escaped = true;
            continue;
        }
        if quote == Some(ch) {
            quote = None;
        } else if quote.is_none() && matches!(ch, '\'' | '"') {
            quote = Some(ch);
        } else if quote.is_none() && ch.is_whitespace() {
            end = index;
            break;
        }
    }
    let Some(targets) = shlex::split(&tail[..end]) else {
        return invalid();
    };
    let [target] = targets.as_slice() else {
        return invalid();
    };
    let task = tail[end..].trim();
    if target.is_empty()
        || !match action {
            "page" | "show" | "cancel" | "open" => task.is_empty(),
            "continue" => !task.is_empty(),
            _ => false,
        }
    {
        return invalid();
    }
    SlashInput::Command(SlashCommand::Agents {
        action: action.into(),
        target: Some(target.clone()),
        task: (!task.is_empty()).then(|| task.to_owned()),
    })
}

fn parse_retry_command(tokens: &[String]) -> SlashInput {
    match tokens {
        [_] => SlashInput::Command(SlashCommand::Retry { model: None }),
        [_, model] if !model.trim().is_empty() => SlashInput::Command(SlashCommand::Retry {
            model: Some(model.clone()),
        }),
        _ => SlashInput::Error("/retry syntax: /retry [model-id]".to_owned()),
    }
}

fn parse_doctor_command(tokens: &[String]) -> SlashInput {
    match tokens {
        [_] => SlashInput::Command(SlashCommand::Doctor { clean: false }),
        [_, action] if action == "clean" => {
            SlashInput::Command(SlashCommand::Doctor { clean: true })
        }
        _ => SlashInput::Error("/doctor syntax: /doctor [clean]".to_owned()),
    }
}

fn parse_purge_command(tokens: &[String]) -> SlashInput {
    match tokens {
        [_, thread_id] if !thread_id.trim().is_empty() => {
            SlashInput::Command(SlashCommand::Purge {
                thread_id: thread_id.clone(),
            })
        }
        _ => SlashInput::Error("/purge syntax: /purge <thread-id>".to_owned()),
    }
}

fn parse_effort_command(tokens: &[String]) -> SlashInput {
    let effort = match tokens.get(1).map(String::as_str) {
        None => None,
        Some("default" | "inherit" | "off") => Some(ReasoningEffortSelection::Default),
        Some(value) => match parse_reasoning_effort(value) {
            Ok(effort) => Some(ReasoningEffortSelection::Effort(effort)),
            Err(error) => return SlashInput::Error(error),
        },
    };
    if tokens.len() > 2 {
        return SlashInput::Error(
            "/effort syntax: /effort [default|low|medium|high|xhigh|max|ultra]".to_owned(),
        );
    }
    SlashInput::Command(SlashCommand::Effort { effort })
}

fn parse_permissions_command(tokens: &[String]) -> SlashInput {
    let unrestricted = match tokens.get(1).map(String::as_str) {
        None => None,
        Some("guarded") => Some(false),
        Some("unrestricted" | "yolo") => Some(true),
        Some(_) => {
            return SlashInput::Error("permissions must be `guarded` or `unrestricted`".to_owned());
        }
    };
    if tokens.len() > 2 {
        return SlashInput::Error(
            "/permissions syntax: /permissions [guarded|unrestricted]".to_owned(),
        );
    }
    SlashInput::Command(SlashCommand::Permissions { unrestricted })
}

fn parse_fork_command(tokens: &[String]) -> SlashInput {
    let Some(thread_id) = tokens.get(1).cloned() else {
        return SlashInput::Error("/fork requires a thread id".to_owned());
    };
    let from_turn_id = match tokens.get(2).map(String::as_str) {
        None => None,
        Some("--from-turn") => {
            let Some(turn_id) = tokens.get(3).cloned() else {
                return SlashInput::Error("--from-turn requires a turn id".to_owned());
            };
            if tokens.len() > 4 {
                return SlashInput::Error("/fork received unexpected arguments".to_owned());
            }
            Some(turn_id)
        }
        Some(_) => {
            return SlashInput::Error(
                "/fork syntax: /fork <thread-id> [--from-turn <turn-id>]".to_owned(),
            );
        }
    };
    SlashInput::Command(SlashCommand::Fork {
        thread_id,
        from_turn_id,
    })
}

fn parse_threads_command(tokens: &[String]) -> SlashInput {
    let limit = tokens.get(1).map(|value| value.parse::<u32>()).transpose();
    match limit {
        Ok(limit) => SlashInput::Command(SlashCommand::Threads {
            limit: limit.unwrap_or(20),
        }),
        Err(_) => SlashInput::Error("/threads limit must be a positive integer".to_owned()),
    }
}

fn parse_auth_command(tokens: &[String]) -> SlashInput {
    match tokens.get(1).map(|value| value.as_str()).unwrap_or("setup") {
        "setup" => SlashInput::Command(SlashCommand::Auth(SlashAuthCommand::Setup)),
        "status" => SlashInput::Command(SlashCommand::Auth(SlashAuthCommand::Status)),
        "protocols" => SlashInput::Command(SlashCommand::Auth(SlashAuthCommand::Protocols)),
        "mock" => SlashInput::Command(SlashCommand::Auth(SlashAuthCommand::Mock)),
        "use" => parse_auth_use(tokens),
        "login" => parse_auth_login(tokens),
        "oauth-login" => parse_auth_oauth_login(tokens),
        "logout" => parse_auth_logout(tokens),
        other => SlashInput::Error(format!(
            "unknown /auth action `{other}`; use setup, status, protocols, mock, use, login, oauth-login or logout"
        )),
    }
}

fn parse_auth_logout(tokens: &[String]) -> SlashInput {
    if tokens.len() > 3 {
        return SlashInput::Error("/auth logout syntax: /auth logout [profile]".to_owned());
    }
    SlashInput::Command(SlashCommand::Auth(SlashAuthCommand::Logout {
        profile: tokens.get(2).cloned(),
    }))
}

fn parse_auth_use(tokens: &[String]) -> SlashInput {
    let Some(profile) = tokens.get(2).cloned() else {
        return SlashInput::Error("/auth use requires a profile name".to_owned());
    };
    let scope = match parse_auth_scope(tokens.get(3).map(String::as_str).unwrap_or("user")) {
        Ok(scope) => scope,
        Err(error) => return SlashInput::Error(error),
    };
    SlashInput::Command(SlashCommand::Auth(SlashAuthCommand::Use { profile, scope }))
}

fn parse_auth_login(tokens: &[String]) -> SlashInput {
    let mut profile = "default".to_owned();
    let mut protocol = ProviderProtocol::OpenAiCompatible;
    let mut base_url = None;
    let mut model = None;
    let mut api_key_env = "GOLUTRA_AGENT_PROVIDER_API_KEY".to_owned();
    let mut api_key = None;
    let mut credential_store = AuthCredentialStore::Disk;
    let mut enable_thinking = false;
    let mut reasoning_effort = None;
    let mut context_window_size = None;
    let mut max_tokens = None;
    let mut custom_headers = Vec::new();
    let mut scope = AuthConfigScope::User;
    let mut index = 2;
    while index < tokens.len() {
        match tokens[index].as_str() {
            "--profile" => {
                index += 1;
                let Some(value) = tokens.get(index) else {
                    return SlashInput::Error("--profile requires a value".to_owned());
                };
                profile = value.clone();
            }
            "--protocol" => {
                index += 1;
                let Some(value) = tokens.get(index) else {
                    return SlashInput::Error("--protocol requires a value".to_owned());
                };
                protocol = match ProviderProtocol::from_config_value(value) {
                    Some(
                        protocol @ (ProviderProtocol::OpenAiCompatible
                        | ProviderProtocol::Anthropic
                        | ProviderProtocol::Gemini
                        | ProviderProtocol::VertexAi
                        | ProviderProtocol::Genai),
                    ) => protocol,
                    Some(other) => {
                        return SlashInput::Error(format!(
                            "custom provider protocol `{}` is not supported by setup",
                            other.id()
                        ));
                    }
                    None => {
                        return SlashInput::Error(
                            "--protocol must be openai-compatible, anthropic, gemini, vertex-ai, or genai"
                                .to_owned(),
                        );
                    }
                };
            }
            "--base-url" => {
                index += 1;
                let Some(value) = tokens.get(index) else {
                    return SlashInput::Error("--base-url requires a value".to_owned());
                };
                base_url = Some(value.clone());
            }
            "--model" => {
                index += 1;
                let Some(value) = tokens.get(index) else {
                    return SlashInput::Error("--model requires a value".to_owned());
                };
                model = Some(value.clone());
            }
            "--api-key-env" => {
                index += 1;
                let Some(value) = tokens.get(index) else {
                    return SlashInput::Error("--api-key-env requires a value".to_owned());
                };
                api_key_env = value.clone();
            }
            "--api-key" => {
                index += 1;
                let Some(value) = tokens.get(index) else {
                    return SlashInput::Error("--api-key requires a value".to_owned());
                };
                api_key = Some(value.clone());
            }
            "--store" => {
                index += 1;
                let Some(value) = tokens.get(index) else {
                    return SlashInput::Error("--store requires a value".to_owned());
                };
                credential_store = match value.as_str() {
                    "disk" => AuthCredentialStore::Disk,
                    "environment" | "env" => AuthCredentialStore::Environment,
                    _ => {
                        return SlashInput::Error("--store must be disk or environment".to_owned());
                    }
                };
            }
            "--enable-thinking" => {
                enable_thinking = true;
            }
            "--reasoning-effort" => {
                index += 1;
                let Some(value) = tokens.get(index) else {
                    return SlashInput::Error("--reasoning-effort requires a value".to_owned());
                };
                reasoning_effort = match parse_reasoning_effort(value) {
                    Ok(value) => Some(value),
                    Err(error) => return SlashInput::Error(error),
                };
            }
            "--context-window-size" => {
                index += 1;
                let Some(value) = tokens.get(index) else {
                    return SlashInput::Error("--context-window-size requires a value".to_owned());
                };
                context_window_size = match parse_positive_u64(value, "--context-window-size") {
                    Ok(value) => Some(value),
                    Err(error) => return SlashInput::Error(error),
                };
            }
            "--max-tokens" => {
                index += 1;
                let Some(value) = tokens.get(index) else {
                    return SlashInput::Error("--max-tokens requires a value".to_owned());
                };
                max_tokens = match parse_positive_u64(value, "--max-tokens") {
                    Ok(value) => Some(value),
                    Err(error) => return SlashInput::Error(error),
                };
            }
            "--header" | "--header-env" => {
                let environment = tokens[index] == "--header-env";
                let flag = tokens[index].clone();
                index += 1;
                let Some(value) = tokens.get(index) else {
                    return SlashInput::Error(format!("{flag} requires NAME=VALUE"));
                };
                let header = match parse_provider_header(value, environment) {
                    Ok(header) => header,
                    Err(error) => return SlashInput::Error(error),
                };
                custom_headers.push(header);
            }
            "--scope" => {
                index += 1;
                let Some(value) = tokens.get(index) else {
                    return SlashInput::Error("--scope requires a value".to_owned());
                };
                scope = match parse_auth_scope(value) {
                    Ok(scope) => scope,
                    Err(error) => return SlashInput::Error(error),
                };
            }
            value => {
                return SlashInput::Error(format!("unknown /auth login option `{value}`"));
            }
        }
        index += 1;
    }
    let Some(base_url) = base_url else {
        return SlashInput::Error("/auth login requires --base-url".to_owned());
    };
    let Some(model) = model else {
        return SlashInput::Error("/auth login requires --model".to_owned());
    };
    SlashInput::Command(SlashCommand::Auth(SlashAuthCommand::Login(Box::new(
        OpenAiCompatibleLogin {
            profile,
            protocol,
            base_url,
            model,
            api_key_env,
            api_key,
            credential_store,
            credential_ref: None,
            generation_config: build_generation_config(
                enable_thinking,
                reasoning_effort,
                context_window_size,
                max_tokens,
            ),
            custom_headers,
            scope,
        },
    ))))
}

fn parse_auth_oauth_login(tokens: &[String]) -> SlashInput {
    let mut descriptor_path = None;
    let mut flow = OAuthFlow::BrowserPkce;
    let mut profile = "default".to_owned();
    let mut protocol = ProviderProtocol::OpenAiCompatible;
    let mut base_url = None;
    let mut model = None;
    let mut credential_store = AuthCredentialStore::Disk;
    let mut no_open_browser = false;
    let mut enable_thinking = false;
    let mut reasoning_effort = None;
    let mut context_window_size = None;
    let mut max_tokens = None;
    let mut index = 2;
    while index < tokens.len() {
        match tokens[index].as_str() {
            "--descriptor" => {
                index += 1;
                let Some(value) = tokens.get(index) else {
                    return SlashInput::Error("--descriptor requires a path".to_owned());
                };
                descriptor_path = Some(value.clone());
            }
            "--flow" => {
                index += 1;
                let Some(value) = tokens.get(index) else {
                    return SlashInput::Error("--flow requires a value".to_owned());
                };
                flow = match value.as_str() {
                    "browser" | "browser-pkce" => OAuthFlow::BrowserPkce,
                    "device" | "device-code" => OAuthFlow::DeviceCode,
                    _ => {
                        return SlashInput::Error("--flow must be browser or device".to_owned());
                    }
                };
            }
            "--profile" => {
                index += 1;
                let Some(value) = tokens.get(index) else {
                    return SlashInput::Error("--profile requires a value".to_owned());
                };
                profile = value.clone();
            }
            "--protocol" => {
                index += 1;
                let Some(value) = tokens.get(index) else {
                    return SlashInput::Error("--protocol requires a value".to_owned());
                };
                protocol = match ProviderProtocol::from_config_value(value) {
                    Some(
                        protocol @ (ProviderProtocol::OpenAiCompatible
                        | ProviderProtocol::Anthropic
                        | ProviderProtocol::Gemini
                        | ProviderProtocol::VertexAi
                        | ProviderProtocol::Genai),
                    ) => protocol,
                    _ => {
                        return SlashInput::Error(
                            "--protocol must be openai-compatible, anthropic, gemini, vertex-ai, or genai"
                                .to_owned(),
                        );
                    }
                };
            }
            "--base-url" => {
                index += 1;
                let Some(value) = tokens.get(index) else {
                    return SlashInput::Error("--base-url requires a value".to_owned());
                };
                base_url = Some(value.clone());
            }
            "--model" => {
                index += 1;
                let Some(value) = tokens.get(index) else {
                    return SlashInput::Error("--model requires a value".to_owned());
                };
                model = Some(value.clone());
            }
            "--store" => {
                index += 1;
                let Some(value) = tokens.get(index) else {
                    return SlashInput::Error("--store requires a value".to_owned());
                };
                credential_store = match value.as_str() {
                    "disk" => AuthCredentialStore::Disk,
                    _ => {
                        return SlashInput::Error("--store must be disk".to_owned());
                    }
                };
            }
            "--no-open-browser" => no_open_browser = true,
            "--enable-thinking" => enable_thinking = true,
            "--reasoning-effort" => {
                index += 1;
                let Some(value) = tokens.get(index) else {
                    return SlashInput::Error("--reasoning-effort requires a value".to_owned());
                };
                reasoning_effort = match parse_reasoning_effort(value) {
                    Ok(value) => Some(value),
                    Err(error) => return SlashInput::Error(error),
                };
            }
            "--context-window-size" => {
                index += 1;
                let Some(value) = tokens.get(index) else {
                    return SlashInput::Error("--context-window-size requires a value".to_owned());
                };
                context_window_size = match parse_positive_u64(value, "--context-window-size") {
                    Ok(value) => Some(value),
                    Err(error) => return SlashInput::Error(error),
                };
            }
            "--max-tokens" => {
                index += 1;
                let Some(value) = tokens.get(index) else {
                    return SlashInput::Error("--max-tokens requires a value".to_owned());
                };
                max_tokens = match parse_positive_u64(value, "--max-tokens") {
                    Ok(value) => Some(value),
                    Err(error) => return SlashInput::Error(error),
                };
            }
            value => {
                return SlashInput::Error(format!("unknown /auth oauth-login option `{value}`"));
            }
        }
        index += 1;
    }
    let Some(descriptor_path) = descriptor_path else {
        return SlashInput::Error("/auth oauth-login requires --descriptor".to_owned());
    };
    let Some(base_url) = base_url else {
        return SlashInput::Error("/auth oauth-login requires --base-url".to_owned());
    };
    let Some(model) = model else {
        return SlashInput::Error("/auth oauth-login requires --model".to_owned());
    };
    SlashInput::Command(SlashCommand::Auth(SlashAuthCommand::OAuthLogin(Box::new(
        OAuthLoginCommand {
            descriptor_path,
            flow,
            profile,
            protocol,
            base_url,
            model,
            credential_store,
            no_open_browser,
            generation_config: build_generation_config(
                enable_thinking,
                reasoning_effort,
                context_window_size,
                max_tokens,
            ),
        },
    ))))
}

fn build_generation_config(
    enable_thinking: bool,
    reasoning_effort: Option<ProviderReasoningEffort>,
    context_window_size: Option<u64>,
    max_tokens: Option<u64>,
) -> Option<ProviderGenerationConfig> {
    let config = ProviderGenerationConfig {
        enable_thinking,
        reasoning_effort,
        context_window_size,
        max_tokens,
    };
    (!config.is_empty()).then_some(config)
}

fn parse_reasoning_effort(value: &str) -> Result<ProviderReasoningEffort, String> {
    match value.trim().to_ascii_lowercase().replace('-', "_").as_str() {
        "low" => Ok(ProviderReasoningEffort::Low),
        "medium" => Ok(ProviderReasoningEffort::Medium),
        "high" => Ok(ProviderReasoningEffort::High),
        "xhigh" | "x_high" => Ok(ProviderReasoningEffort::Xhigh),
        "max" => Ok(ProviderReasoningEffort::Max),
        "ultra" => Ok(ProviderReasoningEffort::Ultra),
        _ => {
            Err("reasoning effort must be one of: low, medium, high, xhigh, max, ultra".to_owned())
        }
    }
}

fn parse_provider_header(
    assignment: &str,
    environment: bool,
) -> Result<ProviderHeaderConfig, String> {
    let (name, value) = assignment
        .split_once('=')
        .ok_or_else(|| "provider header requires NAME=VALUE".to_owned())?;
    let name = name.trim();
    let value = value.trim();
    if name.is_empty() || value.is_empty() {
        return Err("provider header requires non-empty NAME=VALUE".to_owned());
    }
    let header = ProviderHeaderConfig {
        name: name.to_owned(),
        value: if environment {
            ProviderHeaderValue::Environment {
                key: value.to_owned(),
            }
        } else {
            ProviderHeaderValue::Literal {
                value: value.to_owned(),
            }
        },
    };
    header.validate()?;
    Ok(header)
}

fn parse_positive_u64(value: &str, option: &str) -> Result<u64, String> {
    let parsed = value
        .parse::<u64>()
        .map_err(|_| format!("{option} must be a positive integer"))?;
    if parsed == 0 {
        return Err(format!("{option} must be a positive integer"));
    }
    Ok(parsed)
}

fn parse_auth_scope(value: &str) -> Result<AuthConfigScope, String> {
    match value {
        "user" => Ok(AuthConfigScope::User),
        "workspace" => {
            Err("workspace provider config is no longer supported; use `--scope user`".to_owned())
        }
        _ => Err("auth scope must be `user`".to_owned()),
    }
}

#[cfg(test)]
mod tests {
    use golutra_agent_core::{EventId, SessionId};
    use golutra_agent_protocol::{RuntimeEventSource, RuntimeEventType};
    use serde_json::json;

    use super::*;

    #[test]
    fn event_lines_ignore_invalid_json_values() {
        let session_id = SessionId::new();
        let event = RuntimeEvent {
            schema_version: golutra_agent_core::RUNTIME_EVENT_SCHEMA_VERSION,
            causal_context: Default::default(),
            causal_links: Vec::new(),
            id: EventId::new(),
            sequence_no: 7,
            session_id,
            turn_id: None,
            task_id: None,
            parent_event_id: None,
            event_type: RuntimeEventType::CommandAccepted,
            timestamp: chrono::Utc::now(),
            source: RuntimeEventSource::User,
            payload: json!({"summary": "accepted prompt"}),
            payload_ref: None,
            durable: true,
        };

        let lines = event_timeline_lines(&[json!({"bad": true}), json!(event)]);

        assert_eq!(lines.len(), 1);
        assert_eq!(lines[0].sequence_no, 7);
        assert_eq!(lines[0].summary, "accepted prompt");
    }

    #[test]
    fn pane_scroll_distinguishes_new_tail_rows_from_prepended_history() {
        let mut scroll = PaneScrollState::default();
        scroll.reset(20);
        scroll.scroll(TranscriptScrollAction::PageUp, 5);

        scroll.set_row_count(23);
        assert_eq!(scroll.offset_from_bottom, 8);
        assert_eq!(scroll.unseen_rows, 3);

        scroll.set_row_count_after_prepend(25);
        assert_eq!(scroll.offset_from_bottom, 10);
        assert_eq!(scroll.unseen_rows, 3);

        scroll.scroll(TranscriptScrollAction::Bottom, 5);
        assert_eq!(scroll.offset_from_bottom, 0);
        assert_eq!(scroll.unseen_rows, 0);
        scroll.set_row_count(27);
        assert_eq!(scroll.unseen_rows, 0);
    }

    #[test]
    fn slash_parser_keeps_regular_prompts() {
        assert_eq!(
            parse_slash_input("read README.md"),
            SlashInput::Prompt("read README.md".to_owned())
        );
    }

    #[test]
    fn slash_parser_sends_non_command_shapes_as_prompts() {
        let path = "/Users/monkeyz/Downloads/往来账供应商信息维护和短信发送功能开发需求";
        let with_note = format!("{path} 请按这个目录开发");
        for input in [
            path,
            "/tmp/build.log",
            "/var/log/syslog",
            "/README.md",
            "/**",
            "/commit:",
            "/fix_issue",
            "/--",
            "//server/share/notes.md",
            "/help/",
            with_note.as_str(),
        ] {
            assert_eq!(
                parse_slash_input(input),
                SlashInput::Prompt(input.to_owned()),
                "{input}"
            );
            assert!(slash_command_candidates(input).is_empty(), "{input}");
        }
        assert_eq!(parse_slash_input("/"), SlashInput::Prompt("/".to_owned()));
        assert!(!slash_command_candidates("/").is_empty());
        assert_eq!(
            parse_slash_input("/?"),
            SlashInput::Command(SlashCommand::Help)
        );
        assert_eq!(
            parse_slash_input("/help"),
            SlashInput::Command(SlashCommand::Help)
        );
        assert!(matches!(
            parse_slash_input("/does-not-exist"),
            SlashInput::Error(error) if error.contains("unknown slash command")
        ));
    }

    #[test]
    fn slash_parser_accepts_resume_and_auth_login() {
        assert_eq!(
            parse_slash_input("/new"),
            SlashInput::Command(SlashCommand::New)
        );
        assert_eq!(
            parse_slash_input("/export"),
            SlashInput::Command(SlashCommand::Export)
        );
        assert_eq!(
            parse_slash_input("/resume 019f"),
            SlashInput::Command(SlashCommand::Resume {
                thread_id: Some("019f".to_owned())
            })
        );
        assert_eq!(
            parse_slash_input(
                "/auth login --base-url api.golutra.cn --model qwen --api-key-env GOLUTRA_AGENT_KEY --scope user"
            ),
            SlashInput::Command(SlashCommand::Auth(SlashAuthCommand::Login(Box::new(
                OpenAiCompatibleLogin {
                    profile: "default".to_owned(),
                    protocol: ProviderProtocol::OpenAiCompatible,
                    base_url: "api.golutra.cn".to_owned(),
                    model: "qwen".to_owned(),
                    api_key_env: "GOLUTRA_AGENT_KEY".to_owned(),
                    api_key: None,
                    credential_store: AuthCredentialStore::Disk,
                    credential_ref: None,
                    generation_config: None,
                    custom_headers: Vec::new(),
                    scope: AuthConfigScope::User,
                }
            ))))
        );
    }

    #[test]
    fn slash_parser_accepts_session_provider_and_permission_controls() {
        assert_eq!(
            parse_slash_input("/settings"),
            SlashInput::Command(SlashCommand::Settings)
        );
        assert_eq!(
            parse_slash_input("/model gpt-5.6-codex"),
            SlashInput::Command(SlashCommand::Model {
                model: Some("gpt-5.6-codex".to_owned())
            })
        );
        assert_eq!(
            parse_slash_input("/effort high"),
            SlashInput::Command(SlashCommand::Effort {
                effort: Some(ReasoningEffortSelection::Effort(
                    ProviderReasoningEffort::High
                ))
            })
        );
        assert_eq!(
            parse_slash_input("/effort default"),
            SlashInput::Command(SlashCommand::Effort {
                effort: Some(ReasoningEffortSelection::Default)
            })
        );
        assert_eq!(
            parse_slash_input("/permissions unrestricted"),
            SlashInput::Command(SlashCommand::Permissions {
                unrestricted: Some(true)
            })
        );
        assert!(matches!(
            parse_slash_input("/permissions maybe"),
            SlashInput::Error(_)
        ));
    }

    #[test]
    fn slash_parser_accepts_debug_mode_and_detail_switches() {
        assert_eq!(
            parse_slash_input("/debug"),
            SlashInput::Command(SlashCommand::Debug(SlashDebugCommand::ToggleView))
        );
        assert_eq!(
            parse_slash_input("/debug switch"),
            SlashInput::Command(SlashCommand::Debug(
                SlashDebugCommand::ToggleObservationDetail
            ))
        );
        assert!(matches!(
            parse_slash_input("/debug expand"),
            SlashInput::Error(error) if error.contains("/debug [switch]")
        ));
    }

    #[test]
    fn slash_parser_rejects_workspace_auth_scope() {
        assert!(matches!(
            parse_slash_input("/auth login --base-url api.golutra.cn --model qwen --scope workspace"),
            SlashInput::Error(error) if error.contains("workspace provider config is no longer supported")
        ));
    }

    #[test]
    fn slash_parser_accepts_literal_and_environment_provider_headers() {
        let input = parse_slash_input(
            "/auth login --base-url https://api.example.com/v1 --model model-test --header X-Client=golutra --header-env X-Api-Key=PROVIDER_HEADER_KEY",
        );
        let SlashInput::Command(SlashCommand::Auth(SlashAuthCommand::Login(login))) = input else {
            panic!("expected auth login");
        };

        assert_eq!(
            login.custom_headers,
            vec![
                ProviderHeaderConfig {
                    name: "X-Client".to_owned(),
                    value: ProviderHeaderValue::Literal {
                        value: "golutra".to_owned(),
                    },
                },
                ProviderHeaderConfig {
                    name: "X-Api-Key".to_owned(),
                    value: ProviderHeaderValue::Environment {
                        key: "PROVIDER_HEADER_KEY".to_owned(),
                    },
                },
            ]
        );
    }

    #[test]
    fn slash_parser_accepts_auth_generation_config() {
        let input = parse_slash_input(
            "/auth login --base-url api.golutra.cn --model gpt-5.5 --enable-thinking --reasoning-effort high --context-window-size 128000 --max-tokens 512",
        );

        let SlashInput::Command(SlashCommand::Auth(SlashAuthCommand::Login(login))) = input else {
            panic!("expected auth login");
        };
        assert_eq!(
            login.generation_config,
            Some(ProviderGenerationConfig {
                enable_thinking: true,
                reasoning_effort: Some(ProviderReasoningEffort::High),
                context_window_size: Some(128_000),
                max_tokens: Some(512),
            })
        );
    }

    #[test]
    fn slash_parser_accepts_oauth_login_and_logout() {
        let input = parse_slash_input(
            "/auth oauth-login --descriptor oauth.json --flow device --profile qwen --base-url https://api.example.com/v1 --model qwen-coder --reasoning-effort high",
        );
        let SlashInput::Command(SlashCommand::Auth(SlashAuthCommand::OAuthLogin(command))) = input
        else {
            panic!("expected OAuth login command");
        };
        assert_eq!(command.descriptor_path, "oauth.json");
        assert_eq!(command.flow, OAuthFlow::DeviceCode);
        assert_eq!(command.profile, "qwen");
        assert_eq!(
            command.generation_config,
            Some(ProviderGenerationConfig {
                enable_thinking: false,
                reasoning_effort: Some(ProviderReasoningEffort::High),
                context_window_size: None,
                max_tokens: None,
            })
        );
        assert_eq!(
            parse_slash_input("/auth logout qwen"),
            SlashInput::Command(SlashCommand::Auth(SlashAuthCommand::Logout {
                profile: Some("qwen".to_owned()),
            }))
        );
        assert_eq!(
            parse_slash_input("/auth logout"),
            SlashInput::Command(SlashCommand::Auth(SlashAuthCommand::Logout {
                profile: None,
            }))
        );
    }

    #[test]
    fn slash_parser_reports_missing_arguments() {
        assert!(matches!(parse_slash_input("/fork"), SlashInput::Error(_)));
        assert!(matches!(
            parse_slash_input("/auth login --model qwen"),
            SlashInput::Error(_)
        ));
    }

    #[test]
    fn slash_parser_accepts_fork_turn_boundary() {
        assert_eq!(
            parse_slash_input("/fork thread-1 --from-turn turn-1"),
            SlashInput::Command(SlashCommand::Fork {
                thread_id: "thread-1".to_owned(),
                from_turn_id: Some("turn-1".to_owned()),
            })
        );
        assert!(matches!(
            parse_slash_input("/fork thread-1 --from-turn"),
            SlashInput::Error(error) if error.contains("requires a turn id")
        ));
        assert!(matches!(
            parse_slash_input("/fork thread-1 --unknown turn-1"),
            SlashInput::Error(error) if error.contains("syntax")
        ));
    }

    #[test]
    fn slash_parser_accepts_retry_doctor_and_purge_boundaries() {
        assert_eq!(
            parse_slash_input("/retry"),
            SlashInput::Command(SlashCommand::Retry { model: None })
        );
        assert_eq!(
            parse_slash_input("/retry grok-4.5"),
            SlashInput::Command(SlashCommand::Retry {
                model: Some("grok-4.5".to_owned())
            })
        );
        assert_eq!(
            parse_slash_input("/doctor clean"),
            SlashInput::Command(SlashCommand::Doctor { clean: true })
        );
        assert_eq!(
            parse_slash_input("/purge 01KWRWH7SC4Z2A0NAV6X84FCYX"),
            SlashInput::Command(SlashCommand::Purge {
                thread_id: "01KWRWH7SC4Z2A0NAV6X84FCYX".to_owned()
            })
        );
        assert!(matches!(
            parse_slash_input("/doctor scrub"),
            SlashInput::Error(error) if error.contains("/doctor syntax")
        ));
        assert!(matches!(
            parse_slash_input("/purge"),
            SlashInput::Error(error) if error.contains("/purge syntax")
        ));
    }

    #[test]
    fn slash_suggestions_follow_top_level_prefix() {
        assert!(slash_command_suggestions("read README.md").is_empty());
        assert_eq!(
            slash_command_suggestions("/"),
            vec![
                "/help - open contextual keyboard reference".to_owned(),
                "/model - select the model".to_owned(),
                "/resume - open the full-screen session picker".to_owned(),
                "/status - show runtime status".to_owned(),
                "/new - start a new session".to_owned(),
            ]
        );
        assert_eq!(
            slash_command_suggestions("/n"),
            vec!["/new - start a new session".to_owned()]
        );
        assert_eq!(
            slash_command_suggestions("/r"),
            vec![
                "/resume - open the full-screen session picker".to_owned(),
                "/retry - rerun the last task in a fork with an optional model".to_owned(),
            ]
        );
        assert!(matches!(
            parse_slash_input("/paste-image"),
            SlashInput::Error(error) if error.contains("multimodal provider transport")
        ));
    }

    #[test]
    fn slash_suggestions_follow_auth_subcommand_prefix() {
        assert_eq!(
            slash_command_suggestions("/auth "),
            vec![
                "/auth setup - connect provider".to_owned(),
                "/auth status - show provider state".to_owned(),
                "/auth protocols - list protocols".to_owned(),
                "/auth mock - use mock provider".to_owned(),
                "/auth login - save API key profile".to_owned(),
            ]
        );
        assert_eq!(
            slash_command_suggestions("/auth l"),
            vec![
                "/auth login - save API key profile".to_owned(),
                "/auth logout - remove provider credential".to_owned(),
            ]
        );
        assert_eq!(
            slash_command_suggestions("/auth o"),
            vec!["/auth oauth-login - authorize with OAuth descriptor".to_owned()]
        );
    }

    #[test]
    fn login_alias_and_logout_are_executable_candidates() {
        assert_eq!(parse_slash_input("/login"), parse_slash_input("/auth"));
        assert_eq!(
            parse_slash_input("/login status"),
            parse_slash_input("/auth status")
        );
        assert_eq!(
            slash_command_candidates("/login "),
            slash_command_candidates("/auth ")
        );
        for input in ["/l", "/lo", "/login"] {
            let candidates = slash_command_candidates(input);
            let auth = candidates
                .iter()
                .find(|candidate| candidate.command == "/auth")
                .unwrap();
            assert!(auth.execute_on_select);
            assert!(auth.description.contains("alias: login"));
        }
        let logout = slash_command_candidates("/logout");
        assert_eq!(logout.len(), 1);
        assert!(logout[0].execute_on_select);
        assert_eq!(
            parse_slash_input("/logout"),
            SlashInput::Command(SlashCommand::Auth(SlashAuthCommand::ForgetActive))
        );
        assert!(matches!(
            parse_slash_input("/logout all"),
            SlashInput::Error(_)
        ));
    }

    #[test]
    fn slash_suggestions_treat_debug_switch_as_a_first_class_search_result() {
        assert_eq!(
            slash_command_suggestions("/d"),
            vec![
                "/doctor - inspect runtime and artifact storage".to_owned(),
                "/debug - toggle debug view; use /debug switch for detail".to_owned(),
                "/debug switch - toggle expanded or compact observations".to_owned(),
                "/deny - deny pending tool".to_owned(),
                "/detach - clear prompt attachments".to_owned(),
            ]
        );
        assert_eq!(
            slash_command_suggestions("/debug"),
            vec![
                "/debug - toggle debug view; use /debug switch for detail".to_owned(),
                "/debug switch - toggle expanded or compact observations".to_owned(),
            ]
        );
        assert_eq!(
            slash_command_suggestions("/debug "),
            vec!["/debug switch - toggle expanded or compact observations".to_owned()]
        );
    }

    #[test]
    fn slash_candidates_mark_fill_only_commands() {
        for input in [
            "/fork ",
            "/model my-model",
            "/auth login ",
            "/auth login --key value",
        ] {
            assert!(slash_command_candidates(input).is_empty(), "{input}");
        }
        let fork = slash_command_candidates("/f")
            .into_iter()
            .find(|candidate| candidate.command == "/fork")
            .expect("fork candidate");
        let resume = slash_command_candidates("/r")
            .into_iter()
            .find(|candidate| candidate.command == "/resume")
            .expect("resume candidate");

        assert!(!fork.execute_on_select);
        assert!(resume.execute_on_select);
    }
}
