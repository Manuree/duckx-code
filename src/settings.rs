/// Settings page and the `settings.json` document.
use std::collections::{BTreeMap, BTreeSet};

pub use crate::agent::ToolsMode;
use std::path::{Path, PathBuf};
use std::sync::OnceLock;

use serde::{Deserialize, Serialize};

use crate::keys::{self, AssignError};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SettingId {
    /// Spaces inserted for a Tab, and the width of a tab character.
    TabWidth,
    /// Use spaces instead of a tab character.
    IndentWithSpaces,
    /// Ending written when a file is saved. Auto keeps the ending the file already has.
    LineEnding,
    /// Indent new lines from the code around them, and dedent a typed closing bracket.
    AutoIndent,
    /// Click, drag, and wheel in the editor, the sidebar, and the panels.
    Mouse,
    /// Two quick `Esc` presses with nothing to close open the Command Bar.
    DoubleEscCommandBar,
    /// On: type anywhere, as before. Off: Normal, Insert, and Visual modes.
    Modeless,
    /// While Modeless is off, show the keys of the current mode after the mode badge.
    ModeHints,
    /// The mode after start or after turning Modeless off.
    StartMode,
    /// While Modeless is off, the keys of Normal and Visual: Vim or Mnemonic.
    KeyStyle,
    /// Highlight the bracket at the cursor and its partner.
    MatchBrackets,
    /// Color brackets by nesting depth.
    ColorizeBrackets,
    /// Interface colors. `Enter` opens the theme list.
    ColorTheme,
    /// Code colors. `Enter` opens the theme list.
    SyntaxTheme,
    /// Lay the UI out one cell in from every screen edge, the margin filled with
    /// the editor background, so a terminal that colors pane chrome from the edge
    /// rows (Rex) matches the app.
    EdgeMargin,
    /// Cells of the edge margin above the UI.
    EdgeMarginTop,
    /// Cells of the edge margin below the UI.
    EdgeMarginBottom,
    /// Cells of the edge margin left of the UI.
    EdgeMarginLeft,
    /// Cells of the edge margin right of the UI.
    EdgeMarginRight,
    /// Remove spaces at the end of a line on save.
    TrimTrailingSpace,
    /// Add a newline at the end of a file on save.
    FinalNewline,
    /// List dot files and folders in the explorer, file picker, and searches.
    ShowHidden,
    /// One rebindable command chord.
    Binding(&'static str),
    /// Start language servers for open files.
    LanguageServer,
    /// rust-analyzer runs `cargo check` when a file is saved.
    CheckOnSave,
    /// Format the buffer before writing it.
    FormatOnSave,
    /// How strictly pyright checks an open Python file.
    PythonChecking,
    /// One row of Settings → Language servers: built-ins first, then custom servers.
    LspServer(usize),
    /// Type a name to add a custom language server.
    LspAddServer,
    /// The custom server being edited: its name.
    LspCustomName,
    /// Program to start, found on `PATH` or a full path.
    LspCustomCommand,
    /// Arguments, split at spaces; quotes keep a space inside one argument.
    LspCustomArgs,
    /// File extensions it is used for, comma separated.
    LspCustomExtensions,
    /// LSP `languageId` sent for its files. Empty uses the first extension.
    LspCustomLanguageId,
    /// Files that mark a project root, comma separated.
    LspCustomRootMarkers,
    /// The assistant may call tools. Off refuses a turn.
    AiEnabled,
    /// Which default server address the assistant uses.
    AiProvider,
    /// OpenAI-compatible base URL, including `/v1`.
    AiServer,
    /// Model name sent as `model`.
    AiModel,
    /// Mutating tools run without asking Allow / Deny.
    AiAutoApprove,
    /// Optional Bearer token for OpenAI-compatible servers.
    AiApiKey,
    /// Stream assistant tokens with SSE; falls back when the server cannot.
    AiStreaming,
    /// Prompt context window size in tokens (Ollama `num_ctx`). `auto` uses 16384.
    AiContextSize,
    /// Ollama `think: true` when the model supports it.
    AiThink,
    /// `max_tokens` cap. Blank keeps the provider's default.
    AiMaxTokens,
    /// Context window for the current provider and model only.
    AiModelContext,
    /// Longest answer for the current provider and model only.
    AiModelMaxOutput,
    /// Seconds one request may take.
    AiTimeout,
    /// Extra attempts after a 408, 429, or 5xx answer.
    AiRetries,
    /// OpenRouter `X-Title`.
    AiAppName,
    /// OpenRouter `HTTP-Referer`.
    AiReferer,
    /// Forget every remembered server and model.
    AiClearRecent,
    /// Fold older turns into a summary when the prompt nears the context size.
    AiAutoCompact,
    /// Tokens of the newest turns auto compact keeps word for word.
    AiCompactKeep,
    /// Percent of the context size kept free before auto compact starts.
    AiCompactBuffer,
    /// Native tools for the current model: Auto, On, or Off.
    AiModelTools,
    /// What the server said the current model cannot do. `Enter` forgets it.
    AiDetected,
    /// Type a name to add a named provider, copied from the selected one.
    AiProviderAdd,
    /// The selected named provider's name.
    AiProviderName,
    /// The selected named provider's kind (how it is talked to).
    AiProviderKind,
    /// Environment variable whose value wins over the named provider's saved key.
    AiProviderKeyEnv,
    /// Models offered in the Model list for the named provider, comma separated.
    AiProviderModels,
    /// Removes the selected named provider (`Enter` twice).
    AiProviderDelete,
}

/// How a new line is ended. `Auto` keeps the ending detected in the file.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(rename_all = "lowercase")]
pub enum LineEndingPref {
    #[default]
    Auto,
    Lf,
    Crlf,
}

impl LineEndingPref {
    fn index(self) -> usize {
        match self {
            Self::Auto => 0,
            Self::Lf => 1,
            Self::Crlf => 2,
        }
    }

    fn from_index(index: usize) -> Self {
        match index {
            1 => Self::Lf,
            2 => Self::Crlf,
            _ => Self::Auto,
        }
    }

    pub fn as_str(self) -> &'static str {
        match self {
            Self::Auto => "auto",
            Self::Lf => "lf",
            Self::Crlf => "crlf",
        }
    }

    /// `None` while the file's own ending is kept.
    pub fn forced(self) -> Option<crate::buffer::LineEnding> {
        match self {
            Self::Auto => None,
            Self::Lf => Some(crate::buffer::LineEnding::Lf),
            Self::Crlf => Some(crate::buffer::LineEnding::Crlf),
        }
    }
}

/// The mode the editor starts in while Modeless is off.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(rename_all = "lowercase")]
pub enum StartModePref {
    #[default]
    Normal,
    Insert,
}

impl StartModePref {
    fn index(self) -> usize {
        match self {
            Self::Normal => 0,
            Self::Insert => 1,
        }
    }

    fn from_index(index: usize) -> Self {
        if index == 1 {
            Self::Insert
        } else {
            Self::Normal
        }
    }

    pub fn as_str(self) -> &'static str {
        match self {
            Self::Normal => "normal",
            Self::Insert => "insert",
        }
    }
}

/// How pyright and basedpyright check an open file.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(rename_all = "lowercase")]
pub enum PythonCheck {
    Off,
    #[default]
    Basic,
    Standard,
}

impl PythonCheck {
    const CHOICES: [&str; 3] = ["Off", "Basic", "Standard"];

    fn index(self) -> usize {
        match self {
            Self::Off => 0,
            Self::Basic => 1,
            Self::Standard => 2,
        }
    }

    fn from_index(index: usize) -> Self {
        match index {
            0 => Self::Off,
            2 => Self::Standard,
            _ => Self::Basic,
        }
    }

    pub fn as_str(self) -> &'static str {
        match self {
            Self::Off => "off",
            Self::Basic => "basic",
            Self::Standard => "standard",
        }
    }
}

/// Language-server choices stored in `settings.json`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct LspPrefs {
    #[serde(default = "enabled")]
    pub enabled: bool,
    #[serde(default = "enabled")]
    pub check_on_save: bool,
    #[serde(default)]
    pub format_on_save: bool,
    #[serde(default)]
    pub python: PythonCheck,
    /// Servers switched off (`false`) in Settings → Language servers. A server not
    /// listed is On.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub servers: BTreeMap<String, bool>,
    /// Servers the user added.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub custom: Vec<CustomServer>,
}

/// A language server added in Settings → Language servers.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct CustomServer {
    pub name: String,
    #[serde(default)]
    pub command: String,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub args: Vec<String>,
    /// Lowercase, without the dot.
    #[serde(default)]
    pub extensions: Vec<String>,
    /// Empty uses the first extension.
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub language_id: String,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub root_markers: Vec<String>,
}

/// Rows typed as text: assistant text rows, Add server, and the custom server fields.
pub fn is_text_row(id: SettingId) -> bool {
    AiPrefs::is_text(id)
        || matches!(
            id,
            SettingId::LspAddServer
                | SettingId::LspCustomName
                | SettingId::LspCustomCommand
                | SettingId::LspCustomArgs
                | SettingId::LspCustomExtensions
                | SettingId::LspCustomLanguageId
                | SettingId::LspCustomRootMarkers
        )
}

/// Most custom language servers kept.
pub const MAX_CUSTOM_SERVERS: usize = 16;
/// Longest custom server name.
pub const SERVER_NAME_MAX: usize = 40;

/// Splits typed arguments at whitespace. `"..."` or `'...'` keeps spaces inside
/// one argument; a backslash is kept as it is, so Windows paths need no escaping.
pub fn split_args(text: &str) -> Result<Vec<String>, String> {
    let mut args = Vec::new();
    let mut current = String::new();
    let mut started = false;
    let mut quote: Option<char> = None;
    for ch in text.chars() {
        match quote {
            Some(q) if ch == q => quote = None,
            Some(_) => current.push(ch),
            None if ch == '"' || ch == '\'' => {
                quote = Some(ch);
                started = true;
            }
            None if ch.is_whitespace() => {
                if started {
                    args.push(std::mem::take(&mut current));
                    started = false;
                }
            }
            None => {
                current.push(ch);
                started = true;
            }
        }
    }
    if let Some(q) = quote {
        return Err(format!("Arguments have an unclosed {q}"));
    }
    if started {
        args.push(current);
    }
    Ok(args)
}

/// Arguments as they would be typed: an argument with a space, a quote, or
/// nothing in it is quoted.
pub fn join_args(args: &[String]) -> String {
    args.iter()
        .map(|arg| {
            if !arg.is_empty()
                && !arg
                    .chars()
                    .any(|c| c.is_whitespace() || c == '"' || c == '\'')
            {
                arg.clone()
            } else if arg.contains('"') {
                format!("'{arg}'")
            } else {
                format!("\"{arg}\"")
            }
        })
        .collect::<Vec<_>>()
        .join(" ")
}

/// Comma-separated values, trimmed, empty ones and repeats dropped.
pub fn split_list(text: &str) -> Vec<String> {
    let mut out: Vec<String> = Vec::new();
    for item in text
        .split(',')
        .map(str::trim)
        .filter(|item| !item.is_empty())
    {
        if !out.iter().any(|have| have == item) {
            out.push(item.to_string());
        }
    }
    out
}

/// File extensions typed as `zig, .zon ZIG`: lowercase, without dots, no repeats.
pub fn split_extensions(text: &str) -> Vec<String> {
    let mut out: Vec<String> = Vec::new();
    for item in text.split([',', ' ', '\t']) {
        let ext = item.trim().trim_start_matches('.').to_ascii_lowercase();
        if !ext.is_empty() && !out.contains(&ext) {
            out.push(ext);
        }
    }
    out
}

impl LspPrefs {
    /// Check on save, Format on save, and Python checking are shown only while
    /// the language server is On; so is every row of Language servers. A server
    /// row past the custom servers that exist is hidden. Other rows are always shown.
    pub fn visible(&self, id: SettingId) -> bool {
        match id {
            SettingId::CheckOnSave | SettingId::FormatOnSave | SettingId::PythonChecking => {
                self.enabled
            }
            SettingId::LspServer(row) => self.enabled && self.server_row(row).is_some(),
            SettingId::LspAddServer
            | SettingId::LspCustomName
            | SettingId::LspCustomCommand
            | SettingId::LspCustomArgs
            | SettingId::LspCustomExtensions
            | SettingId::LspCustomLanguageId
            | SettingId::LspCustomRootMarkers => self.enabled,
            _ => true,
        }
    }

    /// What server row `row` shows: a built-in, or the custom server at that index.
    pub fn server_row(&self, row: usize) -> Option<ServerRow> {
        let builtins = crate::lsp::registry::builtins().len();
        if row < builtins {
            Some(ServerRow::Builtin(row))
        } else {
            let index = row - builtins;
            (index < self.custom.len()).then_some(ServerRow::Custom(index))
        }
    }

    /// The name a server row is known by in `servers`.
    pub fn server_row_name(&self, row: usize) -> Option<String> {
        match self.server_row(row)? {
            ServerRow::Builtin(index) => Some(crate::lsp::registry::builtins()[index].name.clone()),
            ServerRow::Custom(index) => Some(self.custom[index].name.clone()),
        }
    }

    pub fn server_enabled(&self, name: &str) -> bool {
        self.servers.get(name).copied().unwrap_or(true)
    }

    /// Off is stored; On removes the entry, since On is the default.
    pub fn set_server_enabled(&mut self, name: &str, on: bool) {
        if on {
            self.servers.remove(name);
        } else {
            self.servers.insert(name.to_string(), false);
        }
    }

    pub fn find_custom(&self, name: &str) -> Option<usize> {
        self.custom
            .iter()
            .position(|server| server.name.eq_ignore_ascii_case(name))
    }

    /// Checks a custom server name: not blank, not too long, and not used by a
    /// built-in or another custom server. `except` is the server being renamed.
    pub fn check_server_name(&self, name: &str, except: Option<usize>) -> Result<(), String> {
        if name.is_empty() {
            return Err("A server needs a name".to_string());
        }
        if name.chars().count() > SERVER_NAME_MAX {
            return Err(format!(
                "A server name is at most {SERVER_NAME_MAX} characters"
            ));
        }
        if name.chars().any(char::is_control) {
            return Err("A server name is one line of text".to_string());
        }
        if crate::lsp::registry::builtins()
            .iter()
            .any(|spec| spec.name.eq_ignore_ascii_case(name))
        {
            return Err(format!("{name} is a built-in server"));
        }
        if let Some(index) = self.find_custom(name)
            && Some(index) != except
        {
            return Err(format!("A server named {name} already exists"));
        }
        Ok(())
    }

    /// Drops custom servers a hand-edited file got wrong (blank, clashing, or
    /// repeated names; more than [`MAX_CUSTOM_SERVERS`]) and tidies extensions.
    pub fn tidy(&mut self) -> Vec<String> {
        let mut warnings = Vec::new();
        let mut kept = LspPrefs {
            custom: Vec::new(),
            ..self.clone()
        };
        for mut server in std::mem::take(&mut self.custom) {
            server.name = server.name.trim().to_string();
            if let Err(problem) = kept.check_server_name(&server.name, None) {
                warnings.push(format!("Ignored language server: {problem}"));
                continue;
            }
            if kept.custom.len() >= MAX_CUSTOM_SERVERS {
                warnings.push(format!(
                    "Ignored language server {}: at most {MAX_CUSTOM_SERVERS}",
                    server.name
                ));
                continue;
            }
            server.extensions = split_extensions(&server.extensions.join(","));
            kept.custom.push(server);
        }
        *self = kept;
        warnings
    }

    /// Adds an empty custom server called `name`; its command and extensions are typed next.
    pub fn add_custom(&mut self, name: &str) -> Result<usize, String> {
        self.check_server_name(name, None)?;
        if self.custom.len() >= MAX_CUSTOM_SERVERS {
            return Err(format!("At most {MAX_CUSTOM_SERVERS} custom servers"));
        }
        self.custom.push(CustomServer {
            name: name.to_string(),
            ..CustomServer::default()
        });
        Ok(self.custom.len() - 1)
    }

    /// Removes a custom server and its On/Off entry.
    pub fn delete_custom(&mut self, index: usize) -> Option<CustomServer> {
        if index >= self.custom.len() {
            return None;
        }
        let server = self.custom.remove(index);
        self.servers.remove(&server.name);
        Some(server)
    }

    /// Renames a custom server, keeping its On/Off choice.
    pub fn rename_custom(&mut self, index: usize, name: &str) -> Result<bool, String> {
        let Some(old) = self.custom.get(index).map(|server| server.name.clone()) else {
            return Ok(false);
        };
        if old == name {
            return Ok(false);
        }
        self.check_server_name(name, Some(index))?;
        if let Some(on) = self.servers.remove(&old) {
            self.servers.insert(name.to_string(), on);
        }
        self.custom[index].name = name.to_string();
        Ok(true)
    }
}

/// Which server a Language servers row stands for.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ServerRow {
    /// Index into [`crate::lsp::registry::builtins`].
    Builtin(usize),
    /// Index into [`LspPrefs::custom`].
    Custom(usize),
}

fn enabled() -> bool {
    true
}

impl Default for LspPrefs {
    fn default() -> Self {
        Self {
            enabled: true,
            check_on_save: true,
            format_on_save: false,
            python: PythonCheck::Basic,
            servers: BTreeMap::new(),
            custom: Vec::new(),
        }
    }
}

impl LspPrefs {
    pub fn choice_names(id: SettingId) -> Vec<String> {
        let names: &[&str] = match id {
            SettingId::LanguageServer | SettingId::CheckOnSave | SettingId::FormatOnSave => {
                &["On", "Off"]
            }
            SettingId::PythonChecking => &PythonCheck::CHOICES,
            _ => &[],
        };
        names.iter().map(|name| (*name).to_string()).collect()
    }

    pub fn choice_index(&self, id: SettingId) -> usize {
        match id {
            SettingId::LanguageServer => usize::from(!self.enabled),
            SettingId::CheckOnSave => usize::from(!self.check_on_save),
            SettingId::FormatOnSave => usize::from(!self.format_on_save),
            SettingId::PythonChecking => self.python.index(),
            _ => 0,
        }
    }

    /// Value restored when the list is dismissed.
    pub fn choice_token(&self, id: SettingId) -> String {
        match id {
            SettingId::LanguageServer => on_off(self.enabled),
            SettingId::CheckOnSave => on_off(self.check_on_save),
            SettingId::FormatOnSave => on_off(self.format_on_save),
            SettingId::PythonChecking => self.python.as_str().to_string(),
            _ => String::new(),
        }
    }

    pub fn choice_label(&self, id: SettingId) -> String {
        Self::choice_names(id)
            .get(self.choice_index(id))
            .cloned()
            .unwrap_or_default()
    }

    pub fn set_choice(&mut self, id: SettingId, index: usize) {
        match id {
            SettingId::LanguageServer => self.enabled = index == 0,
            SettingId::CheckOnSave => self.check_on_save = index == 0,
            SettingId::FormatOnSave => self.format_on_save = index == 0,
            SettingId::PythonChecking => self.python = PythonCheck::from_index(index),
            _ => {}
        }
    }

    pub fn restore_choice(&mut self, id: SettingId, token: &str) {
        match id {
            SettingId::LanguageServer => self.enabled = token != "off",
            SettingId::CheckOnSave => self.check_on_save = token != "off",
            SettingId::FormatOnSave => self.format_on_save = token != "off",
            SettingId::PythonChecking => {
                self.python = match token {
                    "off" => PythonCheck::Off,
                    "standard" => PythonCheck::Standard,
                    _ => PythonCheck::Basic,
                };
            }
            _ => {}
        }
    }
}

fn on_off(on: bool) -> String {
    if on { "on" } else { "off" }.to_string()
}

/// Which server the assistant talks to. Ollama uses its native `/api/chat`; the
/// rest speak OpenAI-compatible `/v1/chat/completions`.
#[derive(
    Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize, Default,
)]
pub enum AiProvider {
    #[default]
    #[serde(rename = "ollama")]
    Ollama,
    /// Older files wrote `"openai"` for LM Studio, so that still loads here.
    #[serde(rename = "lmstudio", alias = "openai")]
    LmStudio,
    /// Any server that speaks `/v1/chat/completions` (OpenAI, vLLM, llama.cpp, Groq, ...).
    #[serde(rename = "openai-compatible")]
    OpenaiCompatible,
    #[serde(rename = "openrouter")]
    OpenRouter,
}

impl AiProvider {
    /// Picker order in Settings → AI.
    pub const ALL: [Self; 4] = [
        Self::Ollama,
        Self::LmStudio,
        Self::OpenaiCompatible,
        Self::OpenRouter,
    ];

    pub fn label(self) -> &'static str {
        match self {
            Self::Ollama => "Ollama",
            Self::LmStudio => "LM Studio",
            Self::OpenaiCompatible => "OpenAI-compatible",
            Self::OpenRouter => "OpenRouter",
        }
    }

    pub fn as_str(self) -> &'static str {
        match self {
            Self::Ollama => "ollama",
            Self::LmStudio => "lmstudio",
            Self::OpenaiCompatible => "openai-compatible",
            Self::OpenRouter => "openrouter",
        }
    }

    /// A name typed after `/provider`, or a token saved by an older build.
    pub fn parse(token: &str) -> Option<Self> {
        match token.trim().to_ascii_lowercase().as_str() {
            "ollama" => Some(Self::Ollama),
            "lmstudio" | "lm-studio" | "lm_studio" => Some(Self::LmStudio),
            "openai-compatible" | "openai" | "compatible" | "custom" => {
                Some(Self::OpenaiCompatible)
            }
            "openrouter" | "open-router" => Some(Self::OpenRouter),
            _ => None,
        }
    }

    /// Base URL, including `/v1`, when the server row is empty.
    pub fn default_server(self) -> &'static str {
        match self {
            Self::Ollama => "http://127.0.0.1:11434/v1",
            Self::LmStudio => "http://127.0.0.1:1234/v1",
            Self::OpenaiCompatible => "https://api.openai.com/v1",
            Self::OpenRouter => "https://openrouter.ai/api/v1",
        }
    }

    /// Environment variable that wins over the key saved in `settings.json`.
    pub fn key_env(self) -> Option<&'static str> {
        match self {
            Self::Ollama | Self::LmStudio => None,
            Self::OpenaiCompatible => Some("OPENAI_API_KEY"),
            Self::OpenRouter => Some("OPENROUTER_API_KEY"),
        }
    }

    /// A server on this machine. These keep the legacy 16384-token cap by default.
    pub fn is_local(self) -> bool {
        matches!(self, Self::Ollama | Self::LmStudio)
    }

    fn index(self) -> usize {
        Self::ALL
            .iter()
            .position(|provider| *provider == self)
            .unwrap_or(0)
    }

    fn from_index(index: usize) -> Self {
        Self::ALL.get(index).copied().unwrap_or_default()
    }
}

/// Server, model, and key kept for a provider while another one is selected.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct ProviderProfile {
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub server: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub model: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub api_key: String,
}

impl ProviderProfile {
    fn is_empty(&self) -> bool {
        self.server.is_empty() && self.model.is_empty() && self.api_key.is_empty()
    }
}

/// How many values each recent list keeps.
pub const RECENT_LIMIT: usize = 10;

/// Servers and models typed or used before, newest first, at most [`RECENT_LIMIT`]
/// each. API keys are never kept here.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct AiRecent {
    /// Base URLs per provider.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub servers: BTreeMap<AiProvider, Vec<String>>,
    /// Model names per provider and server, keyed by [`AiRecent::model_key`].
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub models: BTreeMap<String, Vec<String>>,
}

impl AiRecent {
    pub fn is_empty(&self) -> bool {
        self.servers.values().all(Vec::is_empty) && self.models.values().all(Vec::is_empty)
    }

    /// Every remembered value, across all providers.
    pub fn len(&self) -> usize {
        self.servers.values().map(Vec::len).sum::<usize>()
            + self.models.values().map(Vec::len).sum::<usize>()
    }

    /// `ollama http://127.0.0.1:11434/v1`: one provider on one server.
    pub fn model_key(provider: AiProvider, server: &str) -> String {
        format!(
            "{} {}",
            provider.as_str(),
            server.trim().trim_end_matches('/')
        )
    }

    /// Moves `value` to the front. Returns true when the list changed.
    fn push(list: &mut Vec<String>, value: &str) -> bool {
        let value = value.trim();
        if value.is_empty() || list.first().is_some_and(|first| first == value) {
            return false;
        }
        list.retain(|item| item != value);
        list.insert(0, value.to_string());
        list.truncate(RECENT_LIMIT);
        true
    }

    fn remove(list: &mut Vec<String>, value: &str) -> bool {
        let before = list.len();
        list.retain(|item| item != value);
        list.len() != before
    }

    /// Drops empty lists and anything past [`RECENT_LIMIT`] from a hand-edited file.
    fn tidy(&mut self) {
        for list in self.servers.values_mut().chain(self.models.values_mut()) {
            let mut seen = std::collections::BTreeSet::new();
            list.retain(|item| !item.trim().is_empty() && seen.insert(item.clone()));
            list.truncate(RECENT_LIMIT);
        }
        self.servers.retain(|_, list| !list.is_empty());
        self.models.retain(|_, list| !list.is_empty());
    }
}

/// Where the key a request will send comes from.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum KeySource {
    None,
    Saved,
    /// The provider's environment variable, which wins over the saved key.
    Env(String),
}

pub const DEFAULT_TIMEOUT_SECS: u32 = 1800;
pub const TIMEOUT_RANGE: std::ops::RangeInclusive<u32> = 10..=7200;
pub const DEFAULT_RETRIES: u32 = 3;
pub const MAX_RETRIES: u32 = 10;
/// Newest tokens auto compact keeps verbatim, unless the context is too small for that.
pub const DEFAULT_COMPACT_KEEP: u32 = 15_000;
pub const COMPACT_KEEP_RANGE: std::ops::RangeInclusive<u32> = 1_000..=200_000;
/// Percent of the context size left free for the answer before compacting.
pub const DEFAULT_COMPACT_BUFFER: u32 = 15;
pub const COMPACT_BUFFER_RANGE: std::ops::RangeInclusive<u32> = 5..=50;
/// Cap sent to Ollama and LM Studio when Max tokens is blank, as before this setting.
pub const LOCAL_MAX_TOKENS: u32 = 16384;
pub const MAX_TOKENS_LIMIT: u32 = 1_000_000;

/// Assistant choices stored in `settings.json` under `ai`.
///
/// `server`, `model`, and `api_key` belong to the selected `provider`. The other
/// providers keep theirs in `profiles` and get them back when they are selected.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AiPrefs {
    #[serde(default = "enabled")]
    pub enabled: bool,
    #[serde(default)]
    pub provider: AiProvider,
    /// Empty uses [`AiProvider::default_server`].
    #[serde(default)]
    pub server: String,
    #[serde(default)]
    pub model: String,
    /// Optional Bearer token. Empty means no Authorization header, unless the
    /// provider's environment variable is set.
    #[serde(default)]
    pub api_key: String,
    /// When true, apply_edit / create_file / save run without asking.
    #[serde(default)]
    pub auto_approve: bool,
    /// Try SSE streaming first (default on).
    #[serde(default = "enabled")]
    pub streaming: bool,
    /// Context window size sent to Ollama as `num_ctx`. Empty/`auto` → 16384.
    /// LM Studio ignores this (set context in LM Studio).
    #[serde(default = "default_context_size")]
    pub context_size: String,
    /// Prefer Ollama `think: true` when the model supports it.
    #[serde(default = "enabled")]
    pub think: bool,
    /// Blank: 16384 for Ollama / LM Studio, left out for cloud providers.
    /// `off` leaves it out everywhere. A number caps every answer.
    #[serde(default)]
    pub max_tokens: String,
    /// Seconds one request may take, streaming included.
    #[serde(default = "default_timeout")]
    pub request_timeout: u32,
    /// Extra attempts after a 408, 429, or 5xx answer.
    #[serde(default = "default_retries")]
    pub retries: u32,
    /// OpenRouter `X-Title`: the app name shown on openrouter.ai. Empty sends none.
    #[serde(default = "default_app_name")]
    pub openrouter_app_name: String,
    /// OpenRouter `HTTP-Referer`: the app's site. Empty sends none.
    #[serde(default = "default_referer")]
    pub openrouter_referer: String,
    /// Server, model, and key of the providers that are not selected.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub profiles: BTreeMap<AiProvider, ProviderProfile>,
    /// The last servers and models, for the list under the Server and Model rows.
    #[serde(default, skip_serializing_if = "AiRecent::is_empty")]
    pub recent: AiRecent,
    /// Summarize older turns when the prompt would pass the context size minus the buffer.
    #[serde(default = "enabled")]
    pub auto_compact: bool,
    /// Tokens of the newest turns kept word for word when compacting.
    #[serde(default = "default_compact_keep")]
    pub compact_keep: u32,
    /// Percent of the context size kept free before compacting.
    #[serde(default = "default_compact_buffer")]
    pub compact_buffer: u32,
    /// Limits for one model, keyed `"<provider> <model>"` (see [`AiPrefs::model_key`]).
    /// A model without an entry uses Context size and Max tokens.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub model_limits: BTreeMap<String, ModelLimits>,
    /// Native tools per model, keyed `"<provider> <model>"`. A model without an
    /// entry is `Auto`.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub model_tools: BTreeMap<String, ToolsMode>,
    /// Models a server rejected `tools` or `think` for, so the next session does
    /// not ask again.
    #[serde(default, skip_serializing_if = "Detected::is_empty")]
    pub detected: Detected,
    /// Providers the user added and named. Each has its own kind, server, model,
    /// key (or key variable), and models.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub named: Vec<NamedProvider>,
    /// Name of the selected named provider. Empty: the built-in `provider` is
    /// selected. While a named one is selected, `provider` is its kind and
    /// `server` / `model` / `api_key` are its values.
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub active: String,
}

/// Keys are `"<chat url> <model>"`, the same ones the worker learns with.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Detected {
    #[serde(default, skip_serializing_if = "BTreeSet::is_empty")]
    pub no_tools: BTreeSet<String>,
    #[serde(default, skip_serializing_if = "BTreeSet::is_empty")]
    pub no_think: BTreeSet<String>,
}

impl Detected {
    pub fn is_empty(&self) -> bool {
        self.no_tools.is_empty() && self.no_think.is_empty()
    }

    /// Adds what was learned for `key`. Returns whether anything is new.
    pub fn learn(&mut self, key: &str, no_tools: bool, no_think: bool) -> bool {
        let tools = no_tools && self.no_tools.insert(key.to_string());
        let think = no_think && self.no_think.insert(key.to_string());
        tools || think
    }
}

fn default_compact_keep() -> u32 {
    DEFAULT_COMPACT_KEEP
}

fn default_compact_buffer() -> u32 {
    DEFAULT_COMPACT_BUFFER
}

/// One model's own limits. `None` falls back to the global row.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct ModelLimits {
    /// Context window in tokens: Ollama's `num_ctx`, and the history budget everywhere.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub context: Option<u32>,
    /// Longest answer (`max_tokens`, or `num_predict` on Ollama).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max_output: Option<u32>,
}

impl ModelLimits {
    pub fn is_empty(&self) -> bool {
        self.context.is_none() && self.max_output.is_none()
    }
}

/// Context a model may be given on its own row: wider than Context size, for
/// cloud models with very long windows.
pub const MODEL_CONTEXT_RANGE: std::ops::RangeInclusive<u32> = 1024..=2_000_000;

/// A provider the user added: `kind` says how it is talked to (Ollama native,
/// LM Studio, OpenAI-compatible, or OpenRouter headers).
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct NamedProvider {
    pub name: String,
    #[serde(default)]
    pub kind: AiProvider,
    /// Empty uses the kind's default server.
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub server: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub model: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub api_key: String,
    /// Environment variable that wins over `api_key` when it is set. Empty: none.
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub api_key_env: String,
    /// Extra models offered in the Model list.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub models: Vec<String>,
}

/// Longest name a named provider may have.
pub const PROVIDER_NAME_MAX: usize = 40;

fn default_context_size() -> String {
    "16384".to_string()
}

fn default_timeout() -> u32 {
    DEFAULT_TIMEOUT_SECS
}

fn default_retries() -> u32 {
    DEFAULT_RETRIES
}

pub fn default_app_name() -> String {
    "duckx-code".to_string()
}

pub fn default_referer() -> String {
    "https://github.com/Manuree/duckx-code".to_string()
}

impl Default for AiPrefs {
    fn default() -> Self {
        Self {
            enabled: true,
            provider: AiProvider::Ollama,
            server: String::new(),
            model: String::new(),
            api_key: String::new(),
            auto_approve: false,
            streaming: true,
            context_size: default_context_size(),
            think: true,
            max_tokens: String::new(),
            request_timeout: DEFAULT_TIMEOUT_SECS,
            retries: DEFAULT_RETRIES,
            openrouter_app_name: default_app_name(),
            openrouter_referer: default_referer(),
            profiles: BTreeMap::new(),
            recent: AiRecent::default(),
            auto_compact: true,
            compact_keep: DEFAULT_COMPACT_KEEP,
            compact_buffer: DEFAULT_COMPACT_BUFFER,
            model_limits: BTreeMap::new(),
            model_tools: BTreeMap::new(),
            detected: Detected::default(),
            named: Vec::new(),
            active: String::new(),
        }
    }
}

impl AiPrefs {
    pub fn is_text(id: SettingId) -> bool {
        matches!(
            id,
            SettingId::AiServer
                | SettingId::AiModel
                | SettingId::AiApiKey
                | SettingId::AiContextSize
                | SettingId::AiMaxTokens
                | SettingId::AiModelContext
                | SettingId::AiModelMaxOutput
                | SettingId::AiTimeout
                | SettingId::AiRetries
                | SettingId::AiAppName
                | SettingId::AiReferer
                | SettingId::AiCompactKeep
                | SettingId::AiCompactBuffer
                | SettingId::AiProviderAdd
                | SettingId::AiProviderName
                | SettingId::AiProviderKeyEnv
                | SettingId::AiProviderModels
        )
    }

    /// URL the assistant posts to, including `/v1`.
    pub fn endpoint(&self) -> String {
        let server = self.server.trim();
        if server.is_empty() {
            self.provider.default_server().to_string()
        } else {
            server.to_string()
        }
    }

    /// Recent servers for the selected provider, newest first.
    pub fn recent_servers(&self) -> &[String] {
        self.recent
            .servers
            .get(&self.provider)
            .map(Vec::as_slice)
            .unwrap_or(&[])
    }

    /// Recent models for the selected provider on its current server, newest first.
    pub fn recent_models(&self) -> &[String] {
        self.recent
            .models
            .get(&AiRecent::model_key(self.provider, &self.endpoint()))
            .map(Vec::as_slice)
            .unwrap_or(&[])
    }

    /// Remembers the current server (when one is typed) and model. True when a list changed.
    pub fn remember_current(&mut self) -> bool {
        let mut changed = false;
        if !self.server.trim().is_empty() {
            let server = self.endpoint();
            changed |= AiRecent::push(
                self.recent.servers.entry(self.provider).or_default(),
                &server,
            );
        }
        if !self.model.trim().is_empty() {
            let key = AiRecent::model_key(self.provider, &self.endpoint());
            let model = self.model.clone();
            changed |= AiRecent::push(self.recent.models.entry(key).or_default(), &model);
        }
        changed
    }

    /// Forgets one value from the Server or Model list. True when it was there.
    pub fn forget_recent(&mut self, id: SettingId, value: &str) -> bool {
        let removed = match id {
            SettingId::AiServer => self
                .recent
                .servers
                .get_mut(&self.provider)
                .is_some_and(|list| AiRecent::remove(list, value)),
            SettingId::AiModel => {
                let key = AiRecent::model_key(self.provider, &self.endpoint());
                self.recent
                    .models
                    .get_mut(&key)
                    .is_some_and(|list| AiRecent::remove(list, value))
            }
            _ => false,
        };
        self.recent.tidy();
        removed
    }

    /// Entries the Server or Model list shows even with nothing remembered: the
    /// saved value, and for Server the provider's default. Never the API key.
    pub fn seeds_for(&self, id: SettingId) -> Vec<(String, PickSource)> {
        match id {
            SettingId::AiServer => {
                let mut seeds = Vec::new();
                if !self.server.trim().is_empty() {
                    seeds.push((self.endpoint(), PickSource::Current));
                }
                seeds.push((
                    self.provider.default_server().to_string(),
                    PickSource::Default,
                ));
                seeds
            }
            SettingId::AiModel => {
                let mut seeds = Vec::new();
                if !self.model.trim().is_empty() {
                    seeds.push((self.model.trim().to_string(), PickSource::Current));
                }
                if let Some(index) = self.active_named() {
                    for model in &self.named[index].models {
                        seeds.push((model.clone(), PickSource::Saved));
                    }
                }
                seeds
            }
            _ => Vec::new(),
        }
    }

    /// Recent values for a text row. Only Server and Model keep a list.
    pub fn recent_for(&self, id: SettingId) -> &[String] {
        match id {
            SettingId::AiServer => self.recent_servers(),
            SettingId::AiModel => self.recent_models(),
            _ => &[],
        }
    }

    /// Selects `next` and swaps in the server, model, and key it had last time.
    /// The provider being left keeps its own in `profiles`.
    /// Selects a built-in provider, keeping what the current one had.
    pub fn switch_provider(&mut self, next: AiProvider) {
        if next == self.provider && self.active_named().is_none() {
            return;
        }
        self.stash();
        let arriving = self.profiles.remove(&next).unwrap_or_default();
        self.server = arriving.server;
        self.model = arriving.model;
        self.api_key = arriving.api_key;
        self.provider = next;
    }

    /// Puts the selected provider's server, model, and key back where they live:
    /// its named entry, or `profiles` for a built-in. Leaves no provider active.
    fn stash(&mut self) {
        let server = std::mem::take(&mut self.server);
        let model = std::mem::take(&mut self.model);
        let api_key = std::mem::take(&mut self.api_key);
        if let Some(index) = self.active_named() {
            let entry = &mut self.named[index];
            entry.kind = self.provider;
            entry.server = server;
            entry.model = model;
            entry.api_key = api_key;
        } else {
            let leaving = ProviderProfile {
                server,
                model,
                api_key,
            };
            if leaving.is_empty() {
                self.profiles.remove(&self.provider);
            } else {
                self.profiles.insert(self.provider, leaving);
            }
        }
        self.active.clear();
    }

    /// Index of the selected named provider in `named`.
    pub fn active_named(&self) -> Option<usize> {
        if self.active.is_empty() {
            return None;
        }
        self.named
            .iter()
            .position(|entry| entry.name == self.active)
    }

    /// Index of the named provider called `name`, in any case.
    pub fn find_named(&self, name: &str) -> Option<usize> {
        let name = name.trim();
        self.named
            .iter()
            .position(|entry| entry.name.eq_ignore_ascii_case(name))
    }

    /// Selects the named provider called `name`. `false` when there is none.
    pub fn switch_named(&mut self, name: &str) -> bool {
        let Some(index) = self.find_named(name) else {
            return false;
        };
        if self.active_named() == Some(index) {
            return true;
        }
        self.stash();
        let entry = self.named[index].clone();
        self.server = entry.server;
        self.model = entry.model;
        self.api_key = entry.api_key;
        self.provider = entry.kind;
        self.active = entry.name;
        true
    }

    /// Why `name` cannot name a provider, if it cannot. `except` is the entry being renamed.
    fn name_problem(&self, name: &str, except: Option<usize>) -> Option<String> {
        if name.is_empty() {
            return Some("Type a name for the provider".to_string());
        }
        if name.chars().count() > PROVIDER_NAME_MAX {
            return Some(format!(
                "A provider name is at most {PROVIDER_NAME_MAX} characters"
            ));
        }
        let builtin = AiProvider::ALL.iter().any(|provider| {
            provider.label().eq_ignore_ascii_case(name)
                || AiProvider::parse(name) == Some(*provider)
        });
        if builtin {
            return Some(format!("{name} is a built-in provider name"));
        }
        if name.contains(':') {
            return Some("A provider name cannot contain :".to_string());
        }
        if self
            .find_named(name)
            .is_some_and(|index| Some(index) != except)
        {
            return Some(format!("A provider named {name} already exists"));
        }
        None
    }

    /// Adds a named provider of the selected kind and server, and selects it.
    pub fn add_named(&mut self, name: &str) -> Result<(), String> {
        let name = name.trim();
        if let Some(problem) = self.name_problem(name, None) {
            return Err(problem);
        }
        self.named.push(NamedProvider {
            name: name.to_string(),
            kind: self.provider,
            server: self.server.trim().to_string(),
            ..NamedProvider::default()
        });
        self.switch_named(name);
        Ok(())
    }

    /// Renames the selected named provider.
    pub fn rename_named(&mut self, name: &str) -> Result<bool, String> {
        let name = name.trim();
        let Some(index) = self.active_named() else {
            return Ok(false);
        };
        if self.named[index].name == name {
            return Ok(false);
        }
        if let Some(problem) = self.name_problem(name, Some(index)) {
            return Err(problem);
        }
        self.named[index].name = name.to_string();
        self.active = name.to_string();
        Ok(true)
    }

    /// Removes the selected named provider and returns to the built-in of its
    /// kind. Returns the removed name.
    pub fn delete_named(&mut self) -> Option<String> {
        let index = self.active_named()?;
        let removed = self.named.remove(index);
        self.active.clear();
        let arriving = self.profiles.remove(&removed.kind).unwrap_or_default();
        self.server = arriving.server;
        self.model = arriving.model;
        self.api_key = arriving.api_key;
        self.provider = removed.kind;
        Some(removed.name)
    }

    /// The selected provider's name: a named one's name, else the built-in label.
    pub fn provider_name(&self) -> String {
        match self.active_named() {
            Some(index) => self.named[index].name.clone(),
            None => self.provider.label().to_string(),
        }
    }

    /// The environment variable whose value wins over the saved key.
    pub fn key_env_name(&self) -> Option<String> {
        match self.active_named() {
            Some(index) => {
                let name = self.named[index].api_key_env.trim();
                (!name.is_empty()).then(|| name.to_string())
            }
            None => self.provider.key_env().map(str::to_string),
        }
    }

    /// Choice names that depend on what is saved: the Provider list adds the named ones.
    pub fn choice_names_with(&self, id: SettingId) -> Vec<String> {
        let mut names = Self::choice_names(id);
        if id == SettingId::AiProvider {
            names.extend(
                self.named
                    .iter()
                    .map(|entry| format!("{} · {}", entry.name, entry.kind.label())),
            );
        }
        names
    }

    /// The key a request sends and where it came from. A set environment variable wins.
    pub fn resolved_api_key(&self) -> (String, KeySource) {
        self.resolved_api_key_with(|name| std::env::var(name).ok())
    }

    pub fn resolved_api_key_with(
        &self,
        env: impl Fn(&str) -> Option<String>,
    ) -> (String, KeySource) {
        if let Some(name) = self.key_env_name()
            && let Some(value) = env(&name).filter(|value| !value.trim().is_empty())
        {
            return (value.trim().to_string(), KeySource::Env(name));
        }
        let saved = self.api_key.trim();
        if saved.is_empty() {
            (String::new(), KeySource::None)
        } else {
            (saved.to_string(), KeySource::Saved)
        }
    }

    /// `"<provider> <model>"`: the one key for everything kept per model
    /// (`model_limits`, `model_tools`). `provider` is the kind, so a named
    /// provider shares entries with the built-in of its kind. `None` without a model.
    pub fn model_key(&self) -> Option<String> {
        let model = self.model.trim();
        (!model.is_empty()).then(|| format!("{} {model}", self.provider.as_str()))
    }

    /// The current model's own limits (empty when it has none).
    pub fn model_limits(&self) -> ModelLimits {
        self.model_key()
            .and_then(|key| self.model_limits.get(&key).copied())
            .unwrap_or_default()
    }

    /// Changes the current model's limits; an entry with nothing set is removed.
    /// Returns whether anything changed. Without a model nothing is stored.
    pub fn set_model_limits(&mut self, limits: ModelLimits) -> bool {
        let Some(key) = self.model_key() else {
            return false;
        };
        let before = self.model_limits.get(&key).copied().unwrap_or_default();
        if limits.is_empty() {
            self.model_limits.remove(&key);
        } else {
            self.model_limits.insert(key, limits);
        }
        before != limits
    }

    /// `max_tokens` / `num_predict` for this model: its own Max output, else
    /// [`Self::global_max_tokens`]. `None` leaves it out.
    pub fn resolved_max_tokens(&self) -> Option<u32> {
        self.model_limits()
            .max_output
            .filter(|n| (1..=MAX_TOKENS_LIMIT).contains(n))
            .or_else(|| self.global_max_tokens())
    }

    /// The Max tokens row alone, for every model without its own Max output.
    pub fn global_max_tokens(&self) -> Option<u32> {
        let raw = self.max_tokens.trim();
        if raw.is_empty() {
            return self.provider.is_local().then_some(LOCAL_MAX_TOKENS);
        }
        if matches!(raw.to_ascii_lowercase().as_str(), "off" | "none" | "0") {
            return None;
        }
        match raw.parse::<u32>() {
            Ok(n) if (1..=MAX_TOKENS_LIMIT).contains(&n) => Some(n),
            _ => self.provider.is_local().then_some(LOCAL_MAX_TOKENS),
        }
    }

    pub fn resolved_timeout(&self) -> u32 {
        if TIMEOUT_RANGE.contains(&self.request_timeout) {
            self.request_timeout
        } else {
            DEFAULT_TIMEOUT_SECS
        }
    }

    pub fn resolved_retries(&self) -> u32 {
        self.retries.min(MAX_RETRIES)
    }

    pub fn resolved_compact_keep(&self) -> u32 {
        self.compact_keep
            .clamp(*COMPACT_KEEP_RANGE.start(), *COMPACT_KEEP_RANGE.end())
    }

    pub fn resolved_compact_buffer(&self) -> u32 {
        self.compact_buffer
            .clamp(*COMPACT_BUFFER_RANGE.start(), *COMPACT_BUFFER_RANGE.end())
    }

    /// OpenRouter's attribution headers. Other providers get none.
    pub fn extra_headers(&self) -> Vec<(String, String)> {
        if self.provider != AiProvider::OpenRouter {
            return Vec::new();
        }
        let mut headers = Vec::new();
        let referer = self.openrouter_referer.trim();
        if !referer.is_empty() {
            headers.push(("HTTP-Referer".to_string(), referer.to_string()));
        }
        let title = self.openrouter_app_name.trim();
        if !title.is_empty() {
            headers.push(("X-Title".to_string(), title.to_string()));
        }
        headers
    }

    /// Whether an AI row is shown on the settings page. A row that does not apply
    /// is hidden, not greyed (DESIGN.md R5): rows for another provider, rows for a
    /// named provider while a built-in one is selected, rows for the current model
    /// before a model is set, and the auto compact numbers while it is Off. With the
    /// assistant Off only the Assistant row is left. Rows of other sections are shown.
    pub fn visible(&self, id: SettingId) -> bool {
        if !Self::is_ai_row(id) {
            return true;
        }
        if id != SettingId::AiEnabled && !self.enabled {
            return false;
        }
        match id {
            SettingId::AiModelContext
            | SettingId::AiModelMaxOutput
            | SettingId::AiModelTools
            | SettingId::AiDetected => self.model_key().is_some(),
            SettingId::AiCompactKeep | SettingId::AiCompactBuffer => self.auto_compact,
            _ => self.applies(id),
        }
    }

    fn is_ai_row(id: SettingId) -> bool {
        !matches!(
            id,
            SettingId::TabWidth
                | SettingId::IndentWithSpaces
                | SettingId::LineEnding
                | SettingId::AutoIndent
                | SettingId::Mouse
                | SettingId::DoubleEscCommandBar
                | SettingId::Modeless
                | SettingId::ModeHints
                | SettingId::StartMode
                | SettingId::KeyStyle
                | SettingId::MatchBrackets
                | SettingId::ColorizeBrackets
                | SettingId::ColorTheme
                | SettingId::SyntaxTheme
                | SettingId::EdgeMargin
                | SettingId::EdgeMarginTop
                | SettingId::EdgeMarginBottom
                | SettingId::EdgeMarginLeft
                | SettingId::EdgeMarginRight
                | SettingId::TrimTrailingSpace
                | SettingId::FinalNewline
                | SettingId::ShowHidden
                | SettingId::Binding(_)
                | SettingId::LanguageServer
                | SettingId::CheckOnSave
                | SettingId::FormatOnSave
                | SettingId::PythonChecking
        )
    }

    /// Thinking only reaches Ollama's native API; the OpenRouter headers only go
    /// to OpenRouter; the named-provider rows need a named provider.
    pub fn applies(&self, id: SettingId) -> bool {
        match id {
            SettingId::AiThink => self.provider == AiProvider::Ollama,
            SettingId::AiAppName | SettingId::AiReferer => self.provider == AiProvider::OpenRouter,
            SettingId::AiProviderName
            | SettingId::AiProviderKind
            | SettingId::AiProviderKeyEnv
            | SettingId::AiProviderModels
            | SettingId::AiProviderDelete => self.active_named().is_some(),
            _ => true,
        }
    }

    pub fn choice_names(id: SettingId) -> Vec<String> {
        match id {
            SettingId::AiEnabled
            | SettingId::AiAutoApprove
            | SettingId::AiStreaming
            | SettingId::AiThink
            | SettingId::AiAutoCompact => vec!["On".into(), "Off".into()],
            SettingId::AiProvider | SettingId::AiProviderKind => AiProvider::ALL
                .iter()
                .map(|provider| provider.label().to_string())
                .collect(),
            SettingId::AiModelTools => vec!["Auto".into(), "On".into(), "Off".into()],
            _ => Vec::new(),
        }
    }

    pub fn choice_index(&self, id: SettingId) -> usize {
        match id {
            SettingId::AiEnabled => usize::from(!self.enabled),
            SettingId::AiAutoApprove => usize::from(!self.auto_approve),
            SettingId::AiStreaming => usize::from(!self.streaming),
            SettingId::AiThink => usize::from(!self.think),
            SettingId::AiAutoCompact => usize::from(!self.auto_compact),
            SettingId::AiModelTools => self.model_tools_mode() as usize,
            SettingId::AiProvider => match self.active_named() {
                Some(index) => AiProvider::ALL.len() + index,
                None => self.provider.index(),
            },
            SettingId::AiProviderKind => self.provider.index(),
            _ => 0,
        }
    }

    pub fn choice_token(&self, id: SettingId) -> String {
        match id {
            SettingId::AiEnabled => on_off(self.enabled),
            SettingId::AiAutoApprove => on_off(self.auto_approve),
            SettingId::AiStreaming => on_off(self.streaming),
            SettingId::AiThink => on_off(self.think),
            SettingId::AiAutoCompact => on_off(self.auto_compact),
            SettingId::AiModelTools => tools_token(self.model_tools_mode()).to_string(),
            SettingId::AiProvider => match self.active_named() {
                Some(index) => format!("named:{}", self.named[index].name),
                None => self.provider.as_str().to_string(),
            },
            SettingId::AiProviderKind => self.provider.as_str().to_string(),
            _ => String::new(),
        }
    }

    pub fn choice_label(&self, id: SettingId) -> String {
        self.choice_names_with(id)
            .get(self.choice_index(id))
            .cloned()
            .unwrap_or_default()
    }

    pub fn set_choice(&mut self, id: SettingId, index: usize) {
        match id {
            SettingId::AiEnabled => self.enabled = index == 0,
            SettingId::AiAutoApprove => self.auto_approve = index == 0,
            SettingId::AiStreaming => self.streaming = index == 0,
            SettingId::AiThink => self.think = index == 0,
            SettingId::AiAutoCompact => self.auto_compact = index == 0,
            SettingId::AiProvider => match index.checked_sub(AiProvider::ALL.len()) {
                Some(named) => {
                    if let Some(name) = self.named.get(named).map(|entry| entry.name.clone()) {
                        self.switch_named(&name);
                    }
                }
                None => self.switch_provider(AiProvider::from_index(index)),
            },
            SettingId::AiProviderKind if self.active_named().is_some() => {
                self.provider = AiProvider::from_index(index);
            }
            SettingId::AiModelTools => {
                let mode = match index {
                    1 => ToolsMode::On,
                    2 => ToolsMode::Off,
                    _ => ToolsMode::Auto,
                };
                self.set_model_tools(mode);
            }
            _ => {}
        }
    }

    pub fn restore_choice(&mut self, id: SettingId, token: &str) {
        match id {
            SettingId::AiEnabled => self.enabled = token != "off",
            SettingId::AiAutoApprove => self.auto_approve = token != "off",
            SettingId::AiStreaming => self.streaming = token != "off",
            SettingId::AiThink => self.think = token != "off",
            SettingId::AiAutoCompact => self.auto_compact = token != "off",
            SettingId::AiProvider => match token.strip_prefix("named:") {
                Some(name) if self.switch_named(name) => {}
                _ => self.switch_provider(AiProvider::parse(token).unwrap_or_default()),
            },
            SettingId::AiProviderKind if self.active_named().is_some() => {
                self.provider = AiProvider::parse(token).unwrap_or(self.provider);
            }
            SettingId::AiModelTools => {
                let mode = match token {
                    "on" => ToolsMode::On,
                    "off" => ToolsMode::Off,
                    _ => ToolsMode::Auto,
                };
                self.set_model_tools(mode);
            }
            _ => {}
        }
    }

    pub fn reset(&mut self, id: SettingId) {
        match id {
            SettingId::AiEnabled => self.enabled = true,
            SettingId::AiAutoApprove => self.auto_approve = false,
            SettingId::AiStreaming => self.streaming = true,
            SettingId::AiThink => self.think = true,
            SettingId::AiProvider => self.switch_provider(AiProvider::Ollama),
            SettingId::AiServer => self.server.clear(),
            SettingId::AiModel => self.model.clear(),
            SettingId::AiApiKey => self.api_key.clear(),
            SettingId::AiContextSize => self.context_size = default_context_size(),
            SettingId::AiMaxTokens => self.max_tokens.clear(),
            SettingId::AiModelContext => {
                let limits = ModelLimits {
                    context: None,
                    ..self.model_limits()
                };
                self.set_model_limits(limits);
            }
            SettingId::AiModelMaxOutput => {
                let limits = ModelLimits {
                    max_output: None,
                    ..self.model_limits()
                };
                self.set_model_limits(limits);
            }
            SettingId::AiTimeout => self.request_timeout = DEFAULT_TIMEOUT_SECS,
            SettingId::AiRetries => self.retries = DEFAULT_RETRIES,
            SettingId::AiAppName => self.openrouter_app_name = default_app_name(),
            SettingId::AiReferer => self.openrouter_referer = default_referer(),
            SettingId::AiClearRecent => self.recent = AiRecent::default(),
            SettingId::AiProviderKeyEnv | SettingId::AiProviderModels => {
                if let Some(index) = self.active_named() {
                    let entry = &mut self.named[index];
                    if id == SettingId::AiProviderKeyEnv {
                        entry.api_key_env.clear();
                    } else {
                        entry.models.clear();
                    }
                }
            }
            SettingId::AiAutoCompact => self.auto_compact = true,
            SettingId::AiCompactKeep => self.compact_keep = DEFAULT_COMPACT_KEEP,
            SettingId::AiCompactBuffer => self.compact_buffer = DEFAULT_COMPACT_BUFFER,
            SettingId::AiModelTools => self.set_model_tools(ToolsMode::Auto),
            SettingId::AiDetected => {
                let keys = self.detected_keys();
                for key in &keys {
                    self.detected.no_tools.remove(key);
                    self.detected.no_think.remove(key);
                }
            }
            _ => {}
        }
    }

    /// Native tools for the current model. `Auto` without an entry.
    pub fn model_tools_mode(&self) -> ToolsMode {
        self.model_key()
            .and_then(|key| self.model_tools.get(&key).copied())
            .unwrap_or_default()
    }

    /// Sets the current model's tools mode. `Auto` removes the entry.
    pub fn set_model_tools(&mut self, mode: ToolsMode) {
        let Some(key) = self.model_key() else {
            return;
        };
        if mode == ToolsMode::Auto {
            self.model_tools.remove(&key);
        } else {
            self.model_tools.insert(key, mode);
        }
    }

    /// Saved detection keys that belong to the current server and model (either
    /// chat URL: Ollama native or `/v1`).
    pub fn detected_keys(&self) -> Vec<String> {
        let model = self.model.trim();
        if model.is_empty() {
            return Vec::new();
        }
        let server = self.endpoint();
        let mine = [
            crate::agent::capability_key_for(&server, model, true),
            crate::agent::capability_key_for(&server, model, false),
        ];
        mine.into_iter()
            .filter(|key| {
                self.detected.no_tools.contains(key) || self.detected.no_think.contains(key)
            })
            .collect()
    }

    /// `(no tools, no think)` saved for the current server and model.
    pub fn detected_now(&self) -> (bool, bool) {
        let keys = self.detected_keys();
        (
            keys.iter().any(|key| self.detected.no_tools.contains(key)),
            keys.iter().any(|key| self.detected.no_think.contains(key)),
        )
    }

    /// True when the context window is a number the user set, or Ollama, which is
    /// sent `num_ctx` and so really uses it. Otherwise the ctx counter shows `?`.
    pub fn context_size_known(&self) -> bool {
        let raw = self.context_size.trim();
        self.provider == AiProvider::Ollama
            || raw
                .parse::<u32>()
                .is_ok_and(|n| (1024..=262_144).contains(&n))
    }

    /// Context window for this model: its own Model context, else
    /// [`Self::global_context_size`].
    pub fn resolved_context_size(&self) -> u32 {
        self.model_limits()
            .context
            .filter(|n| MODEL_CONTEXT_RANGE.contains(n))
            .unwrap_or_else(|| self.global_context_size())
    }

    /// The Context size row alone, for every model without its own context.
    pub fn global_context_size(&self) -> u32 {
        let raw = self.context_size.trim();
        if raw.is_empty() || raw.eq_ignore_ascii_case("auto") {
            return 16384;
        }
        raw.parse::<u32>()
            .ok()
            .filter(|n| (1024..=262_144).contains(n))
            .unwrap_or(16384)
    }
}

fn tools_token(mode: ToolsMode) -> &'static str {
    match mode {
        ToolsMode::Auto => "auto",
        ToolsMode::On => "on",
        ToolsMode::Off => "off",
    }
}

fn one_cell() -> u16 {
    1
}

fn four() -> u8 {
    4
}

fn enabled_indent() -> bool {
    true
}

fn default_theme_id() -> String {
    "tokyo-night".to_string()
}

/// Indent and line endings. Missing fields keep the built-in defaults.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct EditorPrefs {
    #[serde(default = "four")]
    pub tab_width: u8,
    #[serde(default = "enabled_indent")]
    pub indent_with_spaces: bool,
    #[serde(default)]
    pub line_ending: LineEndingPref,
    /// `Enter` indents after an opener and a typed closer dedents. On by default.
    #[serde(default = "enabled")]
    pub auto_indent: bool,
    /// Capture the mouse for clicks, drags, and the wheel. On by default.
    #[serde(default = "enabled")]
    pub mouse: bool,
    /// Two quick `Esc` presses with nothing to close open the Command Bar. On by default.
    #[serde(default = "enabled")]
    pub double_esc_command_bar: bool,
    /// Type anywhere without modes. On by default; off turns on Normal, Insert, and Visual.
    #[serde(default = "enabled")]
    pub modeless: bool,
    /// Show the keys of the current mode while Modeless is off. On by default.
    #[serde(default = "enabled")]
    pub mode_hints: bool,
    /// The mode after start or after turning Modeless off. Normal by default.
    #[serde(default)]
    pub start_mode: StartModePref,
    /// The keys of Normal and Visual while Modeless is off. Vim by default.
    #[serde(default)]
    pub key_style: crate::modal::KeyStyle,
    /// Highlight the bracket at the cursor and its partner. On by default.
    #[serde(default = "enabled")]
    pub match_brackets: bool,
    /// Color `()[]{}` by nesting depth. On by default.
    #[serde(default = "enabled")]
    pub colorize_brackets: bool,
    /// Lay the UI out one cell in from every screen edge, the margin filled with
    /// the editor background. Off by default. Read from `uniform_edge_rows` too,
    /// the name of the first version of this setting.
    #[serde(default, alias = "uniform_edge_rows")]
    pub edge_margin: bool,
    /// Cells of the edge margin on each side while Edge margin is on, 0 to 5.
    /// 0 is allowed, to see how many cells a terminal such as Rex reads.
    #[serde(default = "one_cell")]
    pub edge_margin_top: u16,
    #[serde(default = "one_cell")]
    pub edge_margin_bottom: u16,
    #[serde(default = "one_cell")]
    pub edge_margin_left: u16,
    #[serde(default = "one_cell")]
    pub edge_margin_right: u16,
}

impl Default for EditorPrefs {
    fn default() -> Self {
        Self {
            tab_width: 4,
            indent_with_spaces: true,
            line_ending: LineEndingPref::Auto,
            auto_indent: true,
            mouse: true,
            double_esc_command_bar: true,
            modeless: true,
            mode_hints: true,
            start_mode: StartModePref::Normal,
            key_style: crate::modal::KeyStyle::Vim,
            match_brackets: true,
            colorize_brackets: true,
            edge_margin: false,
            edge_margin_top: 1,
            edge_margin_bottom: 1,
            edge_margin_left: 1,
            edge_margin_right: 1,
        }
    }
}

impl EditorPrefs {
    /// The sizes of one side of the edge margin, as Settings lists them.
    const EDGE_MARGIN_SIDES: [u16; 6] = [0, 1, 2, 3, 4, 5];

    /// The size of one side of the edge margin, for the four side rows.
    fn edge_margin_side(&self, id: SettingId) -> &u16 {
        match id {
            SettingId::EdgeMarginTop => &self.edge_margin_top,
            SettingId::EdgeMarginBottom => &self.edge_margin_bottom,
            SettingId::EdgeMarginLeft => &self.edge_margin_left,
            _ => &self.edge_margin_right,
        }
    }

    fn edge_margin_side_mut(&mut self, id: SettingId) -> &mut u16 {
        match id {
            SettingId::EdgeMarginTop => &mut self.edge_margin_top,
            SettingId::EdgeMarginBottom => &mut self.edge_margin_bottom,
            SettingId::EdgeMarginLeft => &mut self.edge_margin_left,
            _ => &mut self.edge_margin_right,
        }
    }

    const TAB_WIDTHS: [u8; 3] = [2, 4, 8];

    pub fn choice_names(id: SettingId) -> Vec<String> {
        match id {
            SettingId::TabWidth => Self::TAB_WIDTHS
                .iter()
                .map(|width| width.to_string())
                .collect(),
            SettingId::IndentWithSpaces
            | SettingId::AutoIndent
            | SettingId::Mouse
            | SettingId::DoubleEscCommandBar
            | SettingId::Modeless
            | SettingId::ModeHints
            | SettingId::MatchBrackets
            | SettingId::ColorizeBrackets
            | SettingId::EdgeMargin => vec!["On".into(), "Off".into()],
            SettingId::EdgeMarginTop
            | SettingId::EdgeMarginBottom
            | SettingId::EdgeMarginLeft
            | SettingId::EdgeMarginRight => Self::EDGE_MARGIN_SIDES
                .iter()
                .map(|cells| cells.to_string())
                .collect(),
            SettingId::StartMode => vec!["Normal".into(), "Insert".into()],
            SettingId::KeyStyle => vec!["Vim".into(), "Mnemonic".into()],
            SettingId::LineEnding => vec!["Auto".into(), "LF".into(), "CRLF".into()],
            _ => Vec::new(),
        }
    }

    pub fn choice_index(&self, id: SettingId) -> usize {
        match id {
            SettingId::TabWidth => Self::TAB_WIDTHS
                .iter()
                .position(|width| *width == self.tab_width)
                .unwrap_or(1),
            SettingId::IndentWithSpaces => usize::from(!self.indent_with_spaces),
            SettingId::AutoIndent => usize::from(!self.auto_indent),
            SettingId::Mouse => usize::from(!self.mouse),
            SettingId::DoubleEscCommandBar => usize::from(!self.double_esc_command_bar),
            SettingId::Modeless => usize::from(!self.modeless),
            SettingId::ModeHints => usize::from(!self.mode_hints),
            SettingId::StartMode => self.start_mode.index(),
            SettingId::KeyStyle => self.key_style.index(),
            SettingId::MatchBrackets => usize::from(!self.match_brackets),
            SettingId::ColorizeBrackets => usize::from(!self.colorize_brackets),
            SettingId::EdgeMargin => usize::from(!self.edge_margin),
            SettingId::EdgeMarginTop
            | SettingId::EdgeMarginBottom
            | SettingId::EdgeMarginLeft
            | SettingId::EdgeMarginRight => {
                usize::from(*self.edge_margin_side(id)).min(Self::EDGE_MARGIN_SIDES.len() - 1)
            }
            SettingId::LineEnding => self.line_ending.index(),
            _ => 0,
        }
    }

    pub fn choice_token(&self, id: SettingId) -> String {
        match id {
            SettingId::TabWidth => self.tab_width.to_string(),
            SettingId::IndentWithSpaces => on_off(self.indent_with_spaces),
            SettingId::AutoIndent => on_off(self.auto_indent),
            SettingId::Mouse => on_off(self.mouse),
            SettingId::DoubleEscCommandBar => on_off(self.double_esc_command_bar),
            SettingId::Modeless => on_off(self.modeless),
            SettingId::ModeHints => on_off(self.mode_hints),
            SettingId::StartMode => self.start_mode.as_str().to_string(),
            SettingId::KeyStyle => self.key_style.as_str().to_string(),
            SettingId::MatchBrackets => on_off(self.match_brackets),
            SettingId::ColorizeBrackets => on_off(self.colorize_brackets),
            SettingId::EdgeMargin => on_off(self.edge_margin),
            SettingId::EdgeMarginTop
            | SettingId::EdgeMarginBottom
            | SettingId::EdgeMarginLeft
            | SettingId::EdgeMarginRight => self.edge_margin_side(id).to_string(),
            SettingId::LineEnding => self.line_ending.as_str().to_string(),
            _ => String::new(),
        }
    }

    pub fn choice_label(&self, id: SettingId) -> String {
        Self::choice_names(id)
            .get(self.choice_index(id))
            .cloned()
            .unwrap_or_default()
    }

    pub fn set_choice(&mut self, id: SettingId, index: usize) {
        match id {
            SettingId::TabWidth => {
                if let Some(width) = Self::TAB_WIDTHS.get(index) {
                    self.tab_width = *width;
                }
            }
            SettingId::IndentWithSpaces => self.indent_with_spaces = index == 0,
            SettingId::AutoIndent => self.auto_indent = index == 0,
            SettingId::Mouse => self.mouse = index == 0,
            SettingId::DoubleEscCommandBar => self.double_esc_command_bar = index == 0,
            SettingId::Modeless => self.modeless = index == 0,
            SettingId::ModeHints => self.mode_hints = index == 0,
            SettingId::StartMode => self.start_mode = StartModePref::from_index(index),
            SettingId::KeyStyle => self.key_style = crate::modal::KeyStyle::from_index(index),
            SettingId::MatchBrackets => self.match_brackets = index == 0,
            SettingId::ColorizeBrackets => self.colorize_brackets = index == 0,
            SettingId::EdgeMargin => self.edge_margin = index == 0,
            SettingId::EdgeMarginTop
            | SettingId::EdgeMarginBottom
            | SettingId::EdgeMarginLeft
            | SettingId::EdgeMarginRight => {
                if let Some(cells) = Self::EDGE_MARGIN_SIDES.get(index) {
                    *self.edge_margin_side_mut(id) = *cells;
                }
            }
            SettingId::LineEnding => self.line_ending = LineEndingPref::from_index(index),
            _ => {}
        }
    }

    pub fn restore_choice(&mut self, id: SettingId, token: &str) {
        match id {
            SettingId::TabWidth => {
                self.tab_width = token
                    .parse()
                    .ok()
                    .filter(|width| matches!(width, 2 | 4 | 8))
                    .unwrap_or(4);
            }
            SettingId::IndentWithSpaces => self.indent_with_spaces = token != "off",
            SettingId::AutoIndent => self.auto_indent = token != "off",
            SettingId::Mouse => self.mouse = token != "off",
            SettingId::DoubleEscCommandBar => self.double_esc_command_bar = token != "off",
            SettingId::Modeless => self.modeless = token != "off",
            SettingId::ModeHints => self.mode_hints = token != "off",
            SettingId::StartMode => {
                self.start_mode = if token == "insert" {
                    StartModePref::Insert
                } else {
                    StartModePref::Normal
                };
            }
            SettingId::KeyStyle => {
                self.key_style = crate::modal::KeyStyle::parse(token).unwrap_or_default();
            }
            SettingId::MatchBrackets => self.match_brackets = token != "off",
            SettingId::ColorizeBrackets => self.colorize_brackets = token != "off",
            SettingId::EdgeMargin => self.edge_margin = token == "on",
            SettingId::EdgeMarginTop
            | SettingId::EdgeMarginBottom
            | SettingId::EdgeMarginLeft
            | SettingId::EdgeMarginRight => {
                if let Ok(cells) = token.parse::<u16>()
                    && cells <= crate::ui::EDGE_MARGIN_MAX
                {
                    *self.edge_margin_side_mut(id) = cells;
                }
            }
            SettingId::LineEnding => {
                self.line_ending = match token {
                    "lf" => LineEndingPref::Lf,
                    "crlf" => LineEndingPref::Crlf,
                    _ => LineEndingPref::Auto,
                };
            }
            _ => {}
        }
    }

    pub fn reset(&mut self, id: SettingId) {
        let defaults = Self::default();
        match id {
            SettingId::TabWidth => self.tab_width = defaults.tab_width,
            SettingId::IndentWithSpaces => self.indent_with_spaces = defaults.indent_with_spaces,
            SettingId::AutoIndent => self.auto_indent = defaults.auto_indent,
            SettingId::Mouse => self.mouse = defaults.mouse,
            SettingId::DoubleEscCommandBar => {
                self.double_esc_command_bar = defaults.double_esc_command_bar
            }
            SettingId::Modeless => self.modeless = defaults.modeless,
            SettingId::ModeHints => self.mode_hints = defaults.mode_hints,
            SettingId::StartMode => self.start_mode = defaults.start_mode,
            SettingId::KeyStyle => self.key_style = defaults.key_style,
            SettingId::MatchBrackets => self.match_brackets = defaults.match_brackets,
            SettingId::ColorizeBrackets => self.colorize_brackets = defaults.colorize_brackets,
            SettingId::EdgeMargin => self.edge_margin = defaults.edge_margin,
            SettingId::EdgeMarginTop
            | SettingId::EdgeMarginBottom
            | SettingId::EdgeMarginLeft
            | SettingId::EdgeMarginRight => {
                *self.edge_margin_side_mut(id) = *defaults.edge_margin_side(id);
            }
            SettingId::LineEnding => self.line_ending = defaults.line_ending,
            _ => {}
        }
    }
}

/// Changes applied when a file is written.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
pub struct FilePrefs {
    #[serde(default)]
    pub trim_trailing_space: bool,
    #[serde(default)]
    pub final_newline: bool,
    /// Dot files and folders (`.claude`, `.env`) in the explorer, the file picker,
    /// `@` mentions, and searches. Off by default; `.git` stays hidden either way.
    #[serde(default)]
    pub show_hidden: bool,
}

impl FilePrefs {
    pub fn choice_names(id: SettingId) -> Vec<String> {
        match id {
            SettingId::TrimTrailingSpace | SettingId::FinalNewline | SettingId::ShowHidden => {
                vec!["On".into(), "Off".into()]
            }
            _ => Vec::new(),
        }
    }

    pub fn choice_index(&self, id: SettingId) -> usize {
        let on = match id {
            SettingId::TrimTrailingSpace => self.trim_trailing_space,
            SettingId::FinalNewline => self.final_newline,
            SettingId::ShowHidden => self.show_hidden,
            _ => return 0,
        };
        usize::from(!on)
    }

    pub fn choice_token(&self, id: SettingId) -> String {
        match id {
            SettingId::TrimTrailingSpace => on_off(self.trim_trailing_space),
            SettingId::FinalNewline => on_off(self.final_newline),
            SettingId::ShowHidden => on_off(self.show_hidden),
            _ => String::new(),
        }
    }

    pub fn choice_label(&self, id: SettingId) -> String {
        Self::choice_names(id)
            .get(self.choice_index(id))
            .cloned()
            .unwrap_or_default()
    }

    pub fn set_choice(&mut self, id: SettingId, index: usize) {
        let on = index == 0;
        match id {
            SettingId::TrimTrailingSpace => self.trim_trailing_space = on,
            SettingId::FinalNewline => self.final_newline = on,
            SettingId::ShowHidden => self.show_hidden = on,
            _ => {}
        }
    }

    pub fn restore_choice(&mut self, id: SettingId, token: &str) {
        let on = token != "off";
        match id {
            SettingId::TrimTrailingSpace => self.trim_trailing_space = on,
            SettingId::FinalNewline => self.final_newline = on,
            SettingId::ShowHidden => self.show_hidden = on,
            _ => {}
        }
    }

    pub fn reset(&mut self, id: SettingId) {
        match id {
            SettingId::TrimTrailingSpace => self.trim_trailing_space = false,
            SettingId::FinalNewline => self.final_newline = false,
            SettingId::ShowHidden => self.show_hidden = false,
            _ => {}
        }
    }
}

/// One `settings.json`. Absent fields keep their defaults, so an older file still loads.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SettingsFile {
    #[serde(default = "default_theme_id")]
    pub color_theme: String,
    #[serde(default = "default_theme_id")]
    pub syntax_theme: String,
    #[serde(default)]
    pub editor: EditorPrefs,
    #[serde(default)]
    pub files: FilePrefs,
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub keybindings: BTreeMap<String, String>,
    #[serde(default)]
    pub lsp: LspPrefs,
    #[serde(default)]
    pub ai: AiPrefs,
}

impl Default for SettingsFile {
    fn default() -> Self {
        Self {
            color_theme: default_theme_id(),
            syntax_theme: default_theme_id(),
            editor: EditorPrefs::default(),
            files: FilePrefs::default(),
            keybindings: BTreeMap::new(),
            lsp: LspPrefs::default(),
            ai: AiPrefs::default(),
        }
    }
}

impl SettingsFile {
    pub fn read(path: &Path) -> Result<Option<Self>, String> {
        match std::fs::read_to_string(path) {
            Ok(text) => serde_json::from_str(&text)
                .map(Some)
                .map_err(|err| format!("Cannot load {}: {err}", path.display())),
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => Ok(None),
            Err(err) => Err(format!("Cannot read {}: {err}", path.display())),
        }
    }

    pub fn to_pretty(&self) -> String {
        serde_json::to_string_pretty(self)
            .map(|text| format!("{text}\n"))
            .unwrap_or_default()
    }

    /// Drops a tab width or a chord the editor will not use, and says why.
    pub fn sanitize(&mut self) -> Vec<String> {
        let mut warnings = Vec::new();
        self.ai.recent.tidy();
        if !matches!(self.editor.tab_width, 2 | 4 | 8) {
            warnings.push(format!(
                "Tab width {} is not 2, 4, or 8",
                self.editor.tab_width
            ));
            self.editor.tab_width = 4;
        }
        let mut kept = BTreeMap::new();
        for (id, token) in std::mem::take(&mut self.keybindings) {
            if keys::bindings().iter().all(|binding| binding.id != id) {
                warnings.push(format!("Unknown keybinding \"{id}\""));
                continue;
            }
            let Some(chord) = keys::Chord::parse(&token) else {
                warnings.push(format!("Cannot read keybinding \"{id}\""));
                continue;
            };
            if chord.is_locked() {
                warnings.push(format!("Ignored keybinding \"{id}\" ({})", chord.display()));
                continue;
            }
            kept.insert(id, chord.token());
        }
        self.keybindings = kept;
        warnings.extend(self.lsp.tidy());
        warnings
    }

    pub fn document(&self, dir: &Path) -> (PathBuf, String) {
        (dir.join("settings.json"), self.to_pretty())
    }
}

pub fn assign_binding(
    overrides: &mut BTreeMap<String, String>,
    id: &str,
    token: &str,
) -> Result<String, String> {
    keys::assign(overrides, id, token).map_err(|err| match err {
        AssignError::Locked => "That key stays with the editor".to_string(),
        AssignError::Reserved => keys::Chord::parse(token)
            .and_then(|chord| chord.reserved_reason())
            .unwrap_or("That key stays with the editor")
            .to_string(),
        AssignError::Conflict(label) => {
            let shown = keys::Chord::parse(token)
                .map(|chord| chord.display())
                .unwrap_or_else(|| token.to_string());
            format!("{shown} is {label}")
        }
        AssignError::Blank => "That key is not a chord".to_string(),
    })
}

/// The open theme list for one Appearance row.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ChoiceMenu {
    pub index: usize,
    /// Theme id to restore when the list is dismissed.
    origin: String,
}

impl ChoiceMenu {
    pub fn new(index: usize, origin: String) -> Self {
        Self { index, origin }
    }

    pub fn origin(&self) -> &str {
        &self.origin
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Page {
    pub section: usize,
    pub row: usize,
    /// `true` after the highlighted section has been opened.
    pub inside: bool,
    /// Theme list dropped down from the highlighted row. `None` while it is closed.
    pub menu: Option<ChoiceMenu>,
    /// The highlighted keybinding is waiting for the next key.
    pub capture: bool,
    /// The highlighted server or model row is being typed.
    pub text: Option<TextDraft>,
}

/// Text being typed into a settings row. `Enter` keeps it. `Esc` drops it.
/// Edited with the same line editor as the command bar.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TextDraft {
    pub input: crate::line_edit::LineInput,
    /// Highlighted entry in the list under the row. `None` while typing.
    pub pick: Option<usize>,
    /// What was typed last. The list shows entries that contain it.
    pub filter: String,
}

impl TextDraft {
    /// Longest value a row accepts, in characters.
    pub const LIMIT: usize = 512;

    pub fn new(value: String) -> Self {
        Self {
            input: crate::line_edit::LineInput::new(value),
            pick: None,
            filter: String::new(),
        }
    }

    pub fn value(&self) -> &str {
        self.input.text()
    }
}

/// Where an entry in the list under the Server or Model row comes from.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PickSource {
    /// Typed or used before. `Delete` forgets it.
    Recent,
    /// Listed by the server's `/models`.
    Server,
    /// The value saved now, shown even before anything was remembered.
    Current,
    /// The provider's built-in server.
    Default,
    /// Listed under the named provider's Saved models.
    Saved,
}

impl PickSource {
    /// The tag drawn at the right of the entry.
    pub fn tag(self) -> &'static str {
        match self {
            Self::Recent => "recent",
            Self::Server => "server",
            Self::Current => "current",
            Self::Default => "default",
            Self::Saved => "saved",
        }
    }
}

/// Recent values first, then `seeds` (the saved value and the default), then the
/// server's models, without repeats, keeping the ones that contain `filter` (any
/// case). An empty filter keeps everything.
pub fn pick_list(
    recent: &[String],
    seeds: &[(String, PickSource)],
    listed: &[String],
    filter: &str,
) -> Vec<(String, PickSource)> {
    let needle = filter.trim().to_lowercase();
    let keep = |value: &str| needle.is_empty() || value.to_lowercase().contains(&needle);
    let mut out: Vec<(String, PickSource)> = Vec::new();
    let candidates = recent
        .iter()
        .map(|value| (value, PickSource::Recent))
        .chain(seeds.iter().map(|(value, source)| (value, *source)))
        .chain(listed.iter().map(|value| (value, PickSource::Server)));
    for (value, source) in candidates {
        if value.trim().is_empty() || !keep(value) || out.iter().any(|(have, _)| have == value) {
            continue;
        }
        out.push((value.clone(), source));
    }
    out
}

pub struct Section {
    pub name: &'static str,
    pub items: Vec<Item>,
}

#[derive(Clone, Copy)]
pub struct Item {
    pub label: &'static str,
    pub detail: &'static str,
    pub id: SettingId,
}

fn fixed(name: &'static str, items: &'static [Item]) -> Section {
    Section {
        name,
        items: items.to_vec(),
    }
}

/// One row per server (built-ins, then room for every custom server), then the
/// Add server row and the fields of the custom server being edited.
fn server_items() -> Vec<Item> {
    let rows = crate::lsp::registry::builtins().len() + MAX_CUSTOM_SERVERS;
    let mut items: Vec<Item> = (0..rows)
        .map(|row| Item {
            label: "",
            detail: "",
            id: SettingId::LspServer(row),
        })
        .collect();
    items.extend_from_slice(&[
        Item {
            label: "Add server",
            detail: "Type a name to add your own language server, then fill in its command and extensions.",
            id: SettingId::LspAddServer,
        },
        Item {
            label: "Name",
            detail: "Name of this server, shown in the list and the status bar.",
            id: SettingId::LspCustomName,
        },
        Item {
            label: "Command",
            detail: "Program to start, found on PATH (with PATHEXT on Windows) or a full path. Never run through a shell.",
            id: SettingId::LspCustomCommand,
        },
        Item {
            label: "Arguments",
            detail: "Split at spaces; quotes keep a space inside one argument, e.g. --stdio.",
            id: SettingId::LspCustomArgs,
        },
        Item {
            label: "File extensions",
            detail: "Files this server is used for, separated by commas, e.g. zig, zon.",
            id: SettingId::LspCustomExtensions,
        },
        Item {
            label: "LSP language id",
            detail: "languageId sent for its files. Empty uses the first extension.",
            id: SettingId::LspCustomLanguageId,
        },
        Item {
            label: "Root markers",
            detail: "Files that mark the project folder, separated by commas, e.g. build.zig.",
            id: SettingId::LspCustomRootMarkers,
        },
    ]);
    items
}

pub fn sections() -> &'static [Section] {
    static SECTIONS: OnceLock<Vec<Section>> = OnceLock::new();
    SECTIONS
        .get_or_init(|| {
            let keybindings = keys::bindings()
                .iter()
                .map(|binding| Item {
                    label: binding.label,
                    detail: binding.detail,
                    id: SettingId::Binding(binding.id),
                })
                .collect();
            vec![
                fixed(
                    "Editor",
                    &[
                        Item {
                            label: "Tab width",
                            detail: "Spaces inserted for a Tab.",
                            id: SettingId::TabWidth,
                        },
                        Item {
                            label: "Indent with spaces",
                            detail: "Use spaces instead of a tab character.",
                            id: SettingId::IndentWithSpaces,
                        },
                        Item {
                            label: "Line endings",
                            detail: "Ending written when a file is saved.",
                            id: SettingId::LineEnding,
                        },
                        Item {
                            label: "Auto indent",
                            detail: "Indent after { ( [ or a block opener on Enter; a typed closer dedents.",
                            id: SettingId::AutoIndent,
                        },
                        Item {
                            label: "Mouse",
                            detail: "Click, drag, and scroll in the app. Off: the terminal selects text.",
                            id: SettingId::Mouse,
                        },
                        Item {
                            label: "Double Esc opens Command Bar",
                            detail: "Press Esc twice fast, with nothing to close, to open the Command Bar.",
                            id: SettingId::DoubleEscCommandBar,
                        },
                        Item {
                            label: "Modeless",
                            detail: "On: type anywhere, as always. Off: Normal, Insert, and Visual modes.",
                            id: SettingId::Modeless,
                        },
                        Item {
                            label: "Mode hints",
                            detail: "With Modeless off, show the keys of the current mode after the mode badge in the status bar.",
                            id: SettingId::ModeHints,
                        },
                        Item {
                            label: "Start mode",
                            detail: "With Modeless off, the mode after start or after turning Modeless off.",
                            id: SettingId::StartMode,
                        },
                        Item {
                            label: "Key style",
                            detail: "With Modeless off: Vim keys (yy copy line) or Mnemonic keys (cl copy line).",
                            id: SettingId::KeyStyle,
                        },
                        Item {
                            label: "Match brackets",
                            detail: "Highlight the bracket at the cursor and its pair.",
                            id: SettingId::MatchBrackets,
                        },
                        Item {
                            label: "Colorize bracket pairs",
                            detail: "Color ( ) [ ] { } by how deep they are nested.",
                            id: SettingId::ColorizeBrackets,
                        },
                    ],
                ),
                fixed(
                    "Appearance",
                    &[
                        Item {
                            label: "Color theme",
                            detail: "Colors used for the interface.",
                            id: SettingId::ColorTheme,
                        },
                        Item {
                            label: "Syntax colors",
                            detail: "Colors used for code.",
                            id: SettingId::SyntaxTheme,
                        },
                        Item {
                            label: "Edge margin",
                            detail: "Leave a margin of the editor background around the screen, for terminals like Rex that color pane chrome from the edge rows.",
                            id: SettingId::EdgeMargin,
                        },
                        Item {
                            label: "Edge margin top",
                            detail: "Cells above the UI while Edge margin is on, 0 to 5. Rex reads the top row, so keep this at 1 or more for its pane chrome.",
                            id: SettingId::EdgeMarginTop,
                        },
                        Item {
                            label: "Edge margin bottom",
                            detail: "Cells below the UI while Edge margin is on, 0 to 5. Rex reads the bottom row, so keep this at 1 or more for its pane chrome.",
                            id: SettingId::EdgeMarginBottom,
                        },
                        Item {
                            label: "Edge margin left",
                            detail: "Cells left of the UI while Edge margin is on, 0 to 5.",
                            id: SettingId::EdgeMarginLeft,
                        },
                        Item {
                            label: "Edge margin right",
                            detail: "Cells right of the UI while Edge margin is on, 0 to 5.",
                            id: SettingId::EdgeMarginRight,
                        },
                    ],
                ),
                fixed(
                    "Files",
                    &[
                        Item {
                            label: "Trim trailing space",
                            detail: "Remove spaces at the end of a line on save.",
                            id: SettingId::TrimTrailingSpace,
                        },
                        Item {
                            label: "Final newline",
                            detail: "Add a newline at the end of a file on save.",
                            id: SettingId::FinalNewline,
                        },
                        Item {
                            label: "Show hidden files",
                            detail: "List dot files and folders like .claude and .env. .git stays hidden.",
                            id: SettingId::ShowHidden,
                        },
                    ],
                ),
                Section {
                    name: "Keybindings",
                    items: keybindings,
                },
                fixed(
                    "Language",
                    &[
                        Item {
                            label: "Language server",
                            detail: "Diagnostics, completion, rename, and format.",
                            id: SettingId::LanguageServer,
                        },
                        Item {
                            label: "Check on save",
                            detail: "rust-analyzer runs cargo check when a Rust file is saved.",
                            id: SettingId::CheckOnSave,
                        },
                        Item {
                            label: "Format on save",
                            detail: "Ask the language server to format the file before writing it.",
                            id: SettingId::FormatOnSave,
                        },
                        Item {
                            label: "Python checking",
                            detail: "How strictly pyright checks an open Python file.",
                            id: SettingId::PythonChecking,
                        },
                    ],
                ),
                Section {
                    name: "Language servers",
                    items: server_items(),
                },
                fixed(
                    "AI",
                    &[
                        Item {
                            label: "Assistant",
                            detail: "Let the assistant read files and edit them.",
                            id: SettingId::AiEnabled,
                        },
                        Item {
                            label: "Provider",
                            detail: "Ollama, LM Studio, OpenAI-compatible, OpenRouter, or one you added. Each keeps its own server, model, and key.",
                            id: SettingId::AiProvider,
                        },
                        Item {
                            label: "Server",
                            detail: "Base URL for this provider, including /v1. Empty uses the default.",
                            id: SettingId::AiServer,
                        },
                        Item {
                            label: "Model",
                            detail: "Model name for this provider, e.g. qwen3:8b or anthropic/claude-sonnet-4.",
                            id: SettingId::AiModel,
                        },
                        Item {
                            label: "API key",
                            detail: "Bearer token for this provider. OPENROUTER_API_KEY or OPENAI_API_KEY wins when set.",
                            id: SettingId::AiApiKey,
                        },
                        Item {
                            label: "Model context",
                            detail: "Token window for this model only. Blank uses Context size. Ollama gets it as num_ctx.",
                            id: SettingId::AiModelContext,
                        },
                        Item {
                            label: "Model max output",
                            detail: "Longest answer for this model only. Blank uses Max tokens.",
                            id: SettingId::AiModelMaxOutput,
                        },
                        Item {
                            label: "Model tools",
                            detail: "Native tools for this model. Auto detects; On always sends them; Off uses the text tool prompt.",
                            id: SettingId::AiModelTools,
                        },
                        Item {
                            label: "Detected limits",
                            detail: "What the server said this model cannot do, kept across restarts. Enter forgets it.",
                            id: SettingId::AiDetected,
                        },
                        Item {
                            label: "Max tokens",
                            detail: "Longest answer. Blank: 16384 on Ollama / LM Studio, left out on cloud. off leaves it out.",
                            id: SettingId::AiMaxTokens,
                        },
                        Item {
                            label: "Request timeout",
                            detail: "Seconds one request may take, streaming included. 10 to 7200.",
                            id: SettingId::AiTimeout,
                        },
                        Item {
                            label: "Retries",
                            detail: "Extra tries after 408, 429, or 5xx, waiting longer each time. 0 to 10.",
                            id: SettingId::AiRetries,
                        },
                        Item {
                            label: "Streaming",
                            detail: "Show tokens as they arrive. Falls back if the server cannot stream.",
                            id: SettingId::AiStreaming,
                        },
                        Item {
                            label: "Auto-approve tools",
                            detail: "Run apply_edit, create_file, and save without asking Allow / Deny.",
                            id: SettingId::AiAutoApprove,
                        },
                        Item {
                            label: "Thinking",
                            detail: "Ask Ollama for think: true when the model supports it.",
                            id: SettingId::AiThink,
                        },
                        Item {
                            label: "Context size",
                            detail: "Token window. Sent to Ollama as num_ctx; for every provider the budget auto compact works to. auto = 16384.",
                            id: SettingId::AiContextSize,
                        },
                        Item {
                            label: "Auto compact",
                            detail: "Near the context size, summarize older turns with the same model and keep the newest ones.",
                            id: SettingId::AiAutoCompact,
                        },
                        Item {
                            label: "Keep tokens",
                            detail: "Newest tokens kept word for word when compacting (less on a small context). 1000 to 200000.",
                            id: SettingId::AiCompactKeep,
                        },
                        Item {
                            label: "Compact buffer",
                            detail: "Percent of the context size left free for the answer before compacting. 5 to 50.",
                            id: SettingId::AiCompactBuffer,
                        },
                        Item {
                            label: "OpenRouter app name",
                            detail: "Sent as X-Title so the app shows on openrouter.ai.",
                            id: SettingId::AiAppName,
                        },
                        Item {
                            label: "OpenRouter referer",
                            detail: "Sent as HTTP-Referer. Empty sends none.",
                            id: SettingId::AiReferer,
                        },
                        Item {
                            label: "Add provider",
                            detail: "Type a name to add your own provider, starting from the selected one's kind and server.",
                            id: SettingId::AiProviderAdd,
                        },
                        Item {
                            label: "Provider name",
                            detail: "Name of this named provider, shown in the Provider list and /provider.",
                            id: SettingId::AiProviderName,
                        },
                        Item {
                            label: "Provider kind",
                            detail: "How this named provider is talked to: Ollama, LM Studio, OpenAI-compatible, or OpenRouter.",
                            id: SettingId::AiProviderKind,
                        },
                        Item {
                            label: "API key variable",
                            detail: "Environment variable whose value wins over the saved key, e.g. WORK_OPENAI_KEY. Empty: none.",
                            id: SettingId::AiProviderKeyEnv,
                        },
                        Item {
                            label: "Saved models",
                            detail: "Models offered in the Model list for this provider, separated by commas.",
                            id: SettingId::AiProviderModels,
                        },
                        Item {
                            label: "Delete provider",
                            detail: "Remove this named provider. Enter twice. Its server, model, and key are forgotten.",
                            id: SettingId::AiProviderDelete,
                        },
                        Item {
                            label: "Clear recent history",
                            detail: "Forget the last 10 servers and models kept for every provider.",
                            id: SettingId::AiClearRecent,
                        },
                    ],
                ),
            ]
        })
        .as_slice()
}

impl Page {
    pub fn new() -> Self {
        Self {
            section: 0,
            row: 0,
            inside: false,
            menu: None,
            capture: false,
            text: None,
        }
    }

    pub fn section(&self) -> &'static Section {
        let sections = sections();
        &sections[self.section.min(sections.len().saturating_sub(1))]
    }

    /// Item indexes of the open section that are shown, in order. `page.row` is
    /// always an index into `section().items`, so code that reads the highlighted
    /// item keeps working; only these rows are drawn and reachable.
    pub fn shown_rows(&self, visible: impl Fn(SettingId) -> bool) -> Vec<usize> {
        self.section()
            .items
            .iter()
            .enumerate()
            .filter(|(_, item)| visible(item.id))
            .map(|(index, _)| index)
            .collect()
    }

    /// Section indexes that have at least one shown row. A section whose rows
    /// are all hidden is left out of the list (R5).
    pub fn shown_sections(visible: impl Fn(SettingId) -> bool) -> Vec<usize> {
        sections()
            .iter()
            .enumerate()
            .filter(|(_, section)| section.items.iter().any(|item| visible(item.id)))
            .map(|(index, _)| index)
            .collect()
    }

    /// Moves the highlight in the menu that is open. The highlight wraps and
    /// skips hidden rows and hidden sections.
    pub fn move_cursor(&mut self, delta: isize, visible: impl Fn(SettingId) -> bool) {
        if !self.inside {
            let shown = Self::shown_sections(visible);
            if shown.is_empty() {
                return;
            }
            let next = match shown.iter().position(|at| *at == self.section) {
                Some(at) => (at as isize + delta).rem_euclid(shown.len() as isize) as usize,
                None if delta >= 0 => shown.iter().position(|at| *at > self.section).unwrap_or(0),
                None => shown
                    .iter()
                    .rposition(|at| *at < self.section)
                    .unwrap_or(shown.len() - 1),
            };
            self.section = shown[next];
            return;
        }
        let shown = self.shown_rows(visible);
        if shown.is_empty() {
            return;
        }
        let at = shown.iter().position(|row| *row == self.row);
        let next = match at {
            Some(at) => (at as isize + delta).rem_euclid(shown.len() as isize) as usize,
            // The highlighted row was hidden: step to the nearest one on that side.
            None if delta >= 0 => shown.iter().position(|row| *row > self.row).unwrap_or(0),
            None => shown
                .iter()
                .rposition(|row| *row < self.row)
                .unwrap_or(shown.len() - 1),
        };
        self.row = shown[next];
    }

    pub fn enter(&mut self, visible: impl Fn(SettingId) -> bool) {
        if self.inside || sections().is_empty() {
            return;
        }
        if !Self::shown_sections(&visible).contains(&self.section) {
            return;
        }
        self.inside = true;
        self.row = self.shown_rows(visible).first().copied().unwrap_or(0);
    }

    /// When the highlighted row was just hidden (the provider changed, the model
    /// was cleared, a named provider was deleted), move to the nearest shown row
    /// above it, else below it.
    pub fn settle(&mut self, visible: impl Fn(SettingId) -> bool) {
        if !self.inside {
            let shown = Self::shown_sections(visible);
            if !shown.is_empty() && !shown.contains(&self.section) {
                self.section = shown
                    .iter()
                    .rev()
                    .find(|at| **at < self.section)
                    .or_else(|| shown.first())
                    .copied()
                    .unwrap_or(0);
            }
            return;
        }
        let shown = self.shown_rows(visible);
        if shown.contains(&self.row) {
            return;
        }
        if let Some(row) = shown
            .iter()
            .rev()
            .find(|row| **row < self.row)
            .or_else(|| shown.first())
        {
            self.row = *row;
        }
    }

    /// Leaves the open section. Returns `true` when the page itself should close.
    pub fn back(&mut self) -> bool {
        if self.inside {
            self.inside = false;
            false
        } else {
            true
        }
    }

    pub fn first(&mut self, visible: impl Fn(SettingId) -> bool) {
        if self.inside {
            self.row = self.shown_rows(visible).first().copied().unwrap_or(0);
        } else {
            self.section = Self::shown_sections(visible).first().copied().unwrap_or(0);
        }
    }

    pub fn last(&mut self, visible: impl Fn(SettingId) -> bool) {
        if self.inside {
            self.row = self.shown_rows(visible).last().copied().unwrap_or(0);
        } else {
            self.section = Self::shown_sections(visible)
                .last()
                .copied()
                .unwrap_or(sections().len().saturating_sub(1));
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn menus_open_one_at_a_time_and_back_returns_to_the_list() {
        let mut page = Page::new();
        page.enter(|_| true);
        assert!(page.inside);
        assert_eq!(page.row, 0);
        page.move_cursor(1, |_| true);
        assert_eq!(page.row, 1);
        assert!(!page.back());
        assert!(!page.inside);
        assert_eq!(page.section, 0);
        page.move_cursor(-1, |_| true);
        assert_eq!(page.section, sections().len() - 1);
        assert!(page.back());
    }

    fn ai_rows(ai: &AiPrefs) -> Vec<&'static str> {
        sections()
            .iter()
            .find(|section| section.name == "AI")
            .unwrap()
            .items
            .iter()
            .filter(|item| ai.visible(item.id))
            .map(|item| item.label)
            .collect()
    }

    #[test]
    fn provider_rows_show_only_for_their_provider() {
        let mut ai = AiPrefs::default();
        for (provider, thinking, openrouter) in [
            (AiProvider::Ollama, true, false),
            (AiProvider::LmStudio, false, false),
            (AiProvider::OpenaiCompatible, false, false),
            (AiProvider::OpenRouter, false, true),
        ] {
            ai.switch_provider(provider);
            let rows = ai_rows(&ai);
            assert_eq!(
                rows.contains(&"Thinking"),
                thinking,
                "{provider:?}: {rows:?}"
            );
            assert_eq!(
                rows.contains(&"OpenRouter app name") && rows.contains(&"OpenRouter referer"),
                openrouter,
                "{provider:?}: {rows:?}"
            );
            for always in [
                "Assistant",
                "Provider",
                "Server",
                "Model",
                "API key",
                "Max tokens",
                "Context size",
                "Auto compact",
                "Add provider",
                "Clear recent history",
            ] {
                assert!(rows.contains(&always), "{provider:?} {always}: {rows:?}");
            }
        }
    }

    #[test]
    fn model_rows_wait_for_a_model() {
        let mut ai = AiPrefs::default();
        ai.switch_provider(AiProvider::OpenaiCompatible);
        ai.model = "  ".into();
        let model_rows = [
            "Model context",
            "Model max output",
            "Model tools",
            "Detected limits",
        ];
        let rows = ai_rows(&ai);
        for row in model_rows {
            assert!(!rows.contains(&row), "{row} without a model: {rows:?}");
        }
        ai.model = "gpt-4.1-mini".into();
        let rows = ai_rows(&ai);
        for row in model_rows {
            assert!(rows.contains(&row), "{row} with a model: {rows:?}");
        }
    }

    #[test]
    fn compact_numbers_show_only_while_auto_compact_is_on() {
        let mut ai = AiPrefs::default();
        assert!(ai.auto_compact);
        let rows = ai_rows(&ai);
        assert!(rows.contains(&"Keep tokens") && rows.contains(&"Compact buffer"));
        ai.auto_compact = false;
        let rows = ai_rows(&ai);
        assert!(rows.contains(&"Auto compact"));
        assert!(!rows.contains(&"Keep tokens") && !rows.contains(&"Compact buffer"));
    }

    #[test]
    fn named_provider_rows_show_only_for_a_named_provider() {
        let named = [
            "Provider name",
            "Provider kind",
            "API key variable",
            "Saved models",
            "Delete provider",
        ];
        let mut ai = AiPrefs::default();
        let rows = ai_rows(&ai);
        assert!(rows.contains(&"Add provider"));
        for row in named {
            assert!(!rows.contains(&row), "{row} for a built-in: {rows:?}");
        }
        ai.add_named("Lab").unwrap();
        let rows = ai_rows(&ai);
        for row in named {
            assert!(rows.contains(&row), "{row} for Lab: {rows:?}");
        }
        assert!(rows.contains(&"Add provider"));
    }

    #[test]
    fn assistant_off_leaves_only_its_own_row() {
        let mut ai = AiPrefs {
            enabled: false,
            ..AiPrefs::default()
        };
        assert_eq!(ai_rows(&ai), ["Assistant"]);
        assert!(
            ai.visible(SettingId::TabWidth),
            "other sections are untouched"
        );
        ai.enabled = true;
        assert!(ai_rows(&ai).len() > 10);
    }

    #[test]
    fn language_rows_follow_the_language_server() {
        let mut lsp = LspPrefs::default();
        assert!(lsp.visible(SettingId::FormatOnSave));
        lsp.enabled = false;
        assert!(lsp.visible(SettingId::LanguageServer));
        for id in [
            SettingId::CheckOnSave,
            SettingId::FormatOnSave,
            SettingId::PythonChecking,
        ] {
            assert!(!lsp.visible(id), "{id:?}");
        }
    }

    #[test]
    fn navigation_skips_hidden_rows_and_settles_on_a_neighbour() {
        let mut ai = AiPrefs::default();
        ai.switch_provider(AiProvider::OpenaiCompatible);
        let ai_section = sections().iter().position(|s| s.name == "AI").unwrap();
        let index = |id: SettingId| {
            sections()[ai_section]
                .items
                .iter()
                .position(|item| item.id == id)
                .unwrap()
        };
        let mut page = Page::new();
        page.section = ai_section;
        page.enter(|id| ai.visible(id));
        assert_eq!(page.row, index(SettingId::AiEnabled));
        page.row = index(SettingId::AiApiKey);
        page.move_cursor(1, |id| ai.visible(id));
        assert_eq!(
            page.row,
            index(SettingId::AiMaxTokens),
            "model rows skipped"
        );
        page.move_cursor(-1, |id| ai.visible(id));
        assert_eq!(page.row, index(SettingId::AiApiKey));
        page.last(|id| ai.visible(id));
        assert_eq!(page.row, index(SettingId::AiClearRecent));
        page.move_cursor(-1, |id| ai.visible(id));
        assert_eq!(
            page.row,
            index(SettingId::AiProviderAdd),
            "named rows skipped"
        );

        ai.model = "gpt-4.1-mini".into();
        page.row = index(SettingId::AiModelTools);
        ai.model.clear();
        page.settle(|id| ai.visible(id));
        assert_eq!(
            page.row,
            index(SettingId::AiApiKey),
            "the nearest shown row above"
        );
    }

    #[test]
    fn key_style_is_vim_by_default_and_saves_by_name() {
        use crate::modal::KeyStyle;
        let mut prefs = EditorPrefs::default();
        assert_eq!(prefs.key_style, KeyStyle::Vim);
        assert_eq!(
            EditorPrefs::choice_names(SettingId::KeyStyle),
            ["Vim", "Mnemonic"]
        );
        assert_eq!(prefs.choice_label(SettingId::KeyStyle), "Vim");
        prefs.set_choice(SettingId::KeyStyle, 1);
        assert_eq!(prefs.key_style, KeyStyle::Mnemonic);
        assert_eq!(prefs.choice_token(SettingId::KeyStyle), "mnemonic");
        let json = serde_json::to_string(&prefs).unwrap();
        assert!(json.contains(r#""key_style":"mnemonic""#), "{json}");
        let back: EditorPrefs = serde_json::from_str(&json).unwrap();
        assert_eq!(back.key_style, KeyStyle::Mnemonic);
        prefs.restore_choice(SettingId::KeyStyle, "vim");
        assert_eq!(prefs.key_style, KeyStyle::Vim);
        prefs.restore_choice(SettingId::KeyStyle, "something else");
        assert_eq!(prefs.key_style, KeyStyle::Vim);
        prefs.key_style = KeyStyle::Mnemonic;
        prefs.reset(SettingId::KeyStyle);
        assert_eq!(prefs.key_style, KeyStyle::Vim);
        // An older file without the field keeps Vim.
        let old: EditorPrefs = serde_json::from_str(r#"{"modeless":false}"#).unwrap();
        assert_eq!(old.key_style, KeyStyle::Vim);
    }

    #[test]
    fn an_older_settings_file_keeps_the_new_defaults() {
        let text = r#"{"color_theme":"tokyo-night","syntax_theme":"tokyo-night"}"#;
        let mut file: SettingsFile = serde_json::from_str(text).unwrap();
        assert!(file.sanitize().is_empty());
        assert_eq!(file.editor, EditorPrefs::default());
        assert_eq!(file.files, FilePrefs::default());
        assert_eq!(file.ai, AiPrefs::default());
        assert!(file.keybindings.is_empty());
        file.ai.server = "http://127.0.0.1:11434/v1".into();
        file.ai.model = "qwen2.5-coder".into();
        file.editor.tab_width = 2;
        file.keybindings
            .insert("save".into(), "ctrl+shift+s".into());
        let saved = file.to_pretty();
        let back: SettingsFile = serde_json::from_str(&saved).unwrap();
        assert_eq!(back.editor.tab_width, 2);
        assert_eq!(back.ai.model, "qwen2.5-coder");
        assert_eq!(back.ai.server, "http://127.0.0.1:11434/v1");
        assert_eq!(
            back.keybindings.get("save").map(String::as_str),
            Some("ctrl+shift+s")
        );
        assert!(!saved.contains("\"keybindings\": {}"));
    }

    #[test]
    fn settings_without_compact_keys_load_with_auto_compact_on() {
        let text = r#"{"ai":{"provider":"ollama","model":"qwen3:8b","context_size":"8192"}}"#;
        let file: SettingsFile = serde_json::from_str(text).unwrap();
        assert!(file.ai.auto_compact);
        assert_eq!(file.ai.compact_keep, DEFAULT_COMPACT_KEEP);
        assert_eq!(file.ai.compact_buffer, DEFAULT_COMPACT_BUFFER);
        let mut ai = file.ai;
        ai.auto_compact = false;
        ai.compact_keep = 4_000;
        ai.compact_buffer = 25;
        let back: AiPrefs = serde_json::from_str(&serde_json::to_string(&ai).unwrap()).unwrap();
        assert_eq!(back, ai);
        ai.compact_keep = 5;
        ai.compact_buffer = 99;
        assert_eq!(ai.resolved_compact_keep(), *COMPACT_KEEP_RANGE.start());
        assert_eq!(ai.resolved_compact_buffer(), *COMPACT_BUFFER_RANGE.end());
        assert!(ai.applies(SettingId::AiContextSize));
        ai.switch_provider(AiProvider::OpenRouter);
        assert!(
            ai.applies(SettingId::AiContextSize),
            "the compact budget everywhere"
        );
        assert!(ai.applies(SettingId::AiAutoCompact));
    }

    #[test]
    fn an_older_openai_provider_loads_as_lm_studio_and_keeps_its_fields() {
        let text = r#"{"ai":{"provider":"openai","server":"http://10.0.0.5:1234/v1","model":"qwen","api_key":"k","think":false}}"#;
        let file: SettingsFile = serde_json::from_str(text).unwrap();
        assert_eq!(file.ai.provider, AiProvider::LmStudio);
        assert_eq!(file.ai.server, "http://10.0.0.5:1234/v1");
        assert_eq!(file.ai.model, "qwen");
        assert_eq!(file.ai.api_key, "k");
        assert!(!file.ai.think);
        assert_eq!(file.ai.max_tokens, "");
        assert_eq!(file.ai.request_timeout, DEFAULT_TIMEOUT_SECS);
        assert_eq!(file.ai.retries, DEFAULT_RETRIES);
        assert_eq!(file.ai.openrouter_app_name, "duckx-code");
        assert!(file.ai.profiles.is_empty());
        let saved = file.to_pretty();
        assert!(saved.contains("\"provider\": \"lmstudio\""), "{saved}");
        assert!(!saved.contains("\"profiles\""), "{saved}");
        let back: SettingsFile = serde_json::from_str(&saved).unwrap();
        assert_eq!(back, file);
    }

    #[test]
    fn every_provider_round_trips_through_settings_json() {
        for provider in AiProvider::ALL {
            let mut ai = AiPrefs::default();
            ai.switch_provider(provider);
            let text = serde_json::to_string(&ai).unwrap();
            let back: AiPrefs = serde_json::from_str(&text).unwrap();
            assert_eq!(back.provider, provider, "{text}");
            assert_eq!(AiProvider::parse(provider.as_str()), Some(provider));
            assert_eq!(AiProvider::from_index(provider.index()), provider);
        }
        assert_eq!(AiPrefs::choice_names(SettingId::AiProvider).len(), 4);
    }

    #[test]
    fn switching_providers_keeps_each_ones_server_model_and_key() {
        let mut ai = AiPrefs::default();
        ai.model = "qwen2.5-coder".into();
        ai.switch_provider(AiProvider::OpenRouter);
        assert_eq!(ai.model, "");
        assert_eq!(ai.endpoint(), "https://openrouter.ai/api/v1");
        ai.model = "anthropic/claude-sonnet-4".into();
        ai.api_key = "sk-or".into();
        ai.switch_provider(AiProvider::Ollama);
        assert_eq!(ai.model, "qwen2.5-coder");
        assert_eq!(ai.api_key, "");
        assert_eq!(ai.endpoint(), "http://127.0.0.1:11434/v1");
        let text = serde_json::to_string(&ai).unwrap();
        let mut back: AiPrefs = serde_json::from_str(&text).unwrap();
        back.switch_provider(AiProvider::OpenRouter);
        assert_eq!(back.model, "anthropic/claude-sonnet-4");
        assert_eq!(back.api_key, "sk-or");
        assert!(!back.profiles.contains_key(&AiProvider::OpenRouter));
        assert!(back.profiles.contains_key(&AiProvider::Ollama));
    }

    #[test]
    fn the_provider_environment_variable_wins_over_the_saved_key() {
        let mut ai = AiPrefs::default();
        ai.switch_provider(AiProvider::OpenRouter);
        let env = |name: &str| (name == "OPENROUTER_API_KEY").then(|| " sk-env ".to_string());
        let none = |_: &str| None;
        assert_eq!(
            ai.resolved_api_key_with(none),
            (String::new(), KeySource::None)
        );
        ai.api_key = "sk-saved".into();
        assert_eq!(
            ai.resolved_api_key_with(none),
            ("sk-saved".into(), KeySource::Saved)
        );
        assert_eq!(
            ai.resolved_api_key_with(env),
            ("sk-env".into(), KeySource::Env("OPENROUTER_API_KEY".into()))
        );
        ai.switch_provider(AiProvider::OpenaiCompatible);
        assert_eq!(
            ai.resolved_api_key_with(env),
            (String::new(), KeySource::None)
        );
        ai.switch_provider(AiProvider::Ollama);
        let all = |_: &str| Some("x".to_string());
        assert_eq!(
            ai.resolved_api_key_with(all),
            (String::new(), KeySource::None)
        );
    }

    #[test]
    fn an_older_file_saves_back_unchanged_with_no_named_providers() {
        let text = r#"{"ai":{"provider":"openrouter","model":"x/y","profiles":{"ollama":{"server":"http://10.0.0.2:11434/v1","model":"qwen3"}}}}"#;
        let file: SettingsFile = serde_json::from_str(text).unwrap();
        assert!(file.ai.named.is_empty() && file.ai.active.is_empty());
        let saved = serde_json::to_string(&file.ai).unwrap();
        assert!(
            !saved.contains("named") && !saved.contains("active"),
            "{saved}"
        );
        let back: AiPrefs = serde_json::from_str(&saved).unwrap();
        assert_eq!(back, file.ai);
    }

    #[test]
    fn named_providers_keep_their_own_values_and_the_built_ins_keep_theirs() {
        let mut ai = AiPrefs {
            server: "http://10.0.0.2:11434/v1".into(),
            model: "qwen3:8b".into(),
            ..AiPrefs::default()
        };
        ai.add_named("Work box").unwrap();
        assert_eq!(ai.active, "Work box");
        assert_eq!(
            ai.provider,
            AiProvider::Ollama,
            "starts as the selected kind"
        );
        assert_eq!(ai.server, "http://10.0.0.2:11434/v1", "and server");
        assert_eq!(ai.model, "", "with no model yet");
        ai.model = "llama3.3:70b".into();
        ai.api_key = "work-key".into();

        ai.switch_provider(AiProvider::Ollama);
        assert!(ai.active.is_empty());
        assert_eq!(ai.model, "qwen3:8b", "the built-in Ollama is untouched");
        assert_eq!(ai.api_key, "");
        assert!(ai.switch_named("work BOX"), "names match in any case");
        assert_eq!(ai.model, "llama3.3:70b");
        assert_eq!(ai.api_key, "work-key");

        let saved = serde_json::to_string(&ai).unwrap();
        let back: AiPrefs = serde_json::from_str(&saved).unwrap();
        assert_eq!(back, ai);
        assert!(saved.contains(r#""active":"Work box""#), "{saved}");

        // The Provider list: built-ins, then the named ones.
        let names = ai.choice_names_with(SettingId::AiProvider);
        assert_eq!(names.len(), 5);
        assert_eq!(names[4], "Work box · Ollama");
        assert_eq!(ai.choice_index(SettingId::AiProvider), 4);
        assert_eq!(ai.choice_label(SettingId::AiProvider), "Work box · Ollama");
        let token = ai.choice_token(SettingId::AiProvider);
        ai.set_choice(SettingId::AiProvider, 3);
        assert_eq!(ai.provider, AiProvider::OpenRouter);
        ai.restore_choice(SettingId::AiProvider, &token);
        assert_eq!(ai.active, "Work box");
        assert_eq!(ai.model, "llama3.3:70b");

        // Kind changes how it is talked to, not its values.
        ai.set_choice(SettingId::AiProviderKind, 2);
        assert_eq!(ai.provider, AiProvider::OpenaiCompatible);
        assert_eq!(ai.server, "http://10.0.0.2:11434/v1");
        ai.switch_provider(AiProvider::OpenaiCompatible);
        assert!(ai.active.is_empty());
        assert_eq!(ai.named[0].kind, AiProvider::OpenaiCompatible);
        assert_eq!(ai.server, "", "the built-in OpenAI-compatible has its own");

        // Delete goes back to the built-in of its kind.
        ai.switch_provider(AiProvider::Ollama);
        ai.switch_named("Work box");
        assert_eq!(ai.delete_named().as_deref(), Some("Work box"));
        assert!(ai.named.is_empty() && ai.active.is_empty());
        assert_eq!(ai.provider, AiProvider::OpenaiCompatible);
    }

    #[test]
    fn provider_names_are_checked() {
        let mut ai = AiPrefs::default();
        assert!(ai.add_named("").is_err());
        assert_eq!(
            ai.add_named("OpenRouter").unwrap_err(),
            "OpenRouter is a built-in provider name"
        );
        assert!(ai.add_named("lmstudio").is_err());
        assert!(ai.add_named("a:b").is_err());
        assert!(ai.add_named(&"x".repeat(41)).is_err());
        ai.add_named("Home").unwrap();
        ai.add_named("Work").unwrap();
        assert_eq!(
            ai.add_named("home").unwrap_err(),
            "A provider named home already exists"
        );
        assert!(ai.rename_named("Home").is_err());
        assert_eq!(ai.rename_named("Office"), Ok(true));
        assert_eq!(ai.rename_named("Office"), Ok(false));
        assert_eq!(ai.active, "Office");
        assert_eq!(ai.named[1].name, "Office");
    }

    #[test]
    fn a_named_provider_uses_its_own_key_variable_and_models() {
        let mut ai = AiPrefs::default();
        ai.switch_provider(AiProvider::OpenRouter);
        ai.add_named("Team").unwrap();
        ai.api_key = "saved".into();
        let env = |name: &str| (name == "TEAM_KEY").then(|| "from-env".to_string());
        let openrouter_env = |name: &str| (name == "OPENROUTER_API_KEY").then(|| "or".to_string());
        assert_eq!(
            ai.resolved_api_key_with(openrouter_env),
            ("saved".into(), KeySource::Saved),
            "the kind's variable does not leak into a named provider"
        );
        ai.named[0].api_key_env = "TEAM_KEY".into();
        assert_eq!(
            ai.resolved_api_key_with(env),
            ("from-env".into(), KeySource::Env("TEAM_KEY".into()))
        );
        ai.named[0].models = vec!["a/b".into(), "c/d".into()];
        ai.model = "a/b".into();
        assert_eq!(
            ai.seeds_for(SettingId::AiModel),
            [
                ("a/b".to_string(), PickSource::Current),
                ("a/b".to_string(), PickSource::Saved),
                ("c/d".to_string(), PickSource::Saved),
            ]
        );
        assert!(
            !ai.extra_headers().is_empty(),
            "OpenRouter kind keeps its headers"
        );
        // A hand-edited `active` naming nothing is the built-in.
        ai.active = "Gone".into();
        assert_eq!(ai.active_named(), None);
        assert_eq!(ai.provider_name(), "OpenRouter");
    }

    #[test]
    fn tools_modes_and_detections_round_trip_and_stay_out_of_an_older_file() {
        let text = r#"{"ai":{"provider":"ollama","model":"gemma3"}}"#;
        let file: SettingsFile = serde_json::from_str(text).unwrap();
        assert!(file.ai.model_tools.is_empty() && file.ai.detected.is_empty());
        let saved = serde_json::to_string(&file.ai).unwrap();
        assert!(
            !saved.contains("model_tools") && !saved.contains("detected"),
            "{saved}"
        );

        let mut ai = file.ai;
        ai.set_model_tools(ToolsMode::On);
        let key = crate::agent::capability_key_for(&ai.endpoint(), "gemma3", true);
        assert!(ai.detected.learn(&key, false, true));
        assert!(!ai.detected.learn(&key, false, true), "already known");
        let saved = serde_json::to_string(&ai).unwrap();
        assert!(
            saved.contains(r#""model_tools":{"ollama gemma3":"on"}"#),
            "{saved}"
        );
        assert!(
            saved.contains(r#""detected":{"no_think":["http://127.0.0.1:11434/api/chat gemma3"]}"#),
            "{saved}"
        );
        let back: AiPrefs = serde_json::from_str(&saved).unwrap();
        assert_eq!(back, ai);
        assert_eq!(back.detected_now(), (false, true));
        ai.model = "other".into();
        assert_eq!(ai.detected_now(), (false, false));
        ai.model = "gemma3".into();
        ai.reset(SettingId::AiDetected);
        assert!(ai.detected.is_empty());
        assert_eq!(
            AiPrefs::choice_names(SettingId::AiModelTools),
            ["Auto", "On", "Off"]
        );
    }

    #[test]
    fn model_limits_round_trip_and_stay_out_of_an_older_file() {
        let text = r#"{"ai":{"provider":"ollama","model":"qwen3:8b","max_tokens":"1000"}}"#;
        let file: SettingsFile = serde_json::from_str(text).unwrap();
        assert!(file.ai.model_limits.is_empty());
        assert_eq!(file.ai.resolved_max_tokens(), Some(1000));
        let saved = serde_json::to_string(&file.ai).unwrap();
        assert!(!saved.contains("model_limits"), "{saved}");

        let mut ai = file.ai;
        assert!(ai.set_model_limits(ModelLimits {
            context: Some(131_072),
            max_output: None,
        }));
        assert!(!ai.set_model_limits(ai.model_limits()), "no change");
        let saved = serde_json::to_string(&ai).unwrap();
        assert!(
            saved.contains(r#""model_limits":{"ollama qwen3:8b":{"context":131072}}"#),
            "{saved}"
        );
        let back: AiPrefs = serde_json::from_str(&saved).unwrap();
        assert_eq!(back, ai);
        assert_eq!(back.resolved_context_size(), 131_072);
        assert_eq!(back.global_context_size(), 16384);
        assert_eq!(
            back.resolved_max_tokens(),
            Some(1000),
            "Max tokens still applies"
        );

        // A hand-edited value out of range falls back to the global row.
        ai.model_limits.insert(
            "ollama qwen3:8b".into(),
            ModelLimits {
                context: Some(10),
                max_output: Some(0),
            },
        );
        assert_eq!(ai.resolved_context_size(), 16384);
        assert_eq!(ai.resolved_max_tokens(), Some(1000));
        ai.reset(SettingId::AiModelContext);
        ai.reset(SettingId::AiModelMaxOutput);
        assert!(ai.model_limits.is_empty());
        ai.model.clear();
        assert!(!ai.set_model_limits(ModelLimits {
            context: Some(4096),
            max_output: None,
        }));
        assert!(ai.model_limits.is_empty());
    }

    #[test]
    fn max_tokens_blank_keeps_the_local_cap_and_omits_it_for_cloud() {
        let mut ai = AiPrefs::default();
        assert_eq!(ai.resolved_max_tokens(), Some(LOCAL_MAX_TOKENS));
        ai.switch_provider(AiProvider::LmStudio);
        assert_eq!(ai.resolved_max_tokens(), Some(LOCAL_MAX_TOKENS));
        ai.switch_provider(AiProvider::OpenRouter);
        assert_eq!(ai.resolved_max_tokens(), None);
        ai.max_tokens = "4096".into();
        assert_eq!(ai.resolved_max_tokens(), Some(4096));
        ai.switch_provider(AiProvider::Ollama);
        ai.max_tokens = "off".into();
        assert_eq!(ai.resolved_max_tokens(), None);
        ai.max_tokens = "lots".into();
        assert_eq!(ai.resolved_max_tokens(), Some(LOCAL_MAX_TOKENS));
    }

    #[test]
    fn only_openrouter_gets_attribution_headers() {
        let mut ai = AiPrefs::default();
        for provider in [
            AiProvider::Ollama,
            AiProvider::LmStudio,
            AiProvider::OpenaiCompatible,
        ] {
            ai.switch_provider(provider);
            assert!(ai.extra_headers().is_empty(), "{provider:?}");
        }
        ai.switch_provider(AiProvider::OpenRouter);
        assert_eq!(
            ai.extra_headers(),
            vec![
                ("HTTP-Referer".to_string(), default_referer()),
                ("X-Title".to_string(), "duckx-code".to_string()),
            ]
        );
        ai.openrouter_referer.clear();
        assert_eq!(ai.extra_headers().len(), 1);
    }

    #[test]
    fn out_of_range_timeout_and_retries_fall_back() {
        let mut ai = AiPrefs::default();
        ai.request_timeout = 1;
        ai.retries = 99;
        assert_eq!(ai.resolved_timeout(), DEFAULT_TIMEOUT_SECS);
        assert_eq!(ai.resolved_retries(), MAX_RETRIES);
    }

    #[test]
    fn the_saved_value_and_default_seed_the_lists_but_never_the_key() {
        let mut ai = AiPrefs::default();
        ai.switch_provider(AiProvider::LmStudio);
        assert_eq!(
            ai.seeds_for(SettingId::AiServer),
            [("http://127.0.0.1:1234/v1".to_string(), PickSource::Default)]
        );
        assert!(ai.seeds_for(SettingId::AiModel).is_empty());
        ai.server = "http://10.0.0.9:1234/v1".into();
        ai.model = " prism-ml/bonsai-27b ".into();
        ai.api_key = "sk-secret".into();
        assert_eq!(
            ai.seeds_for(SettingId::AiServer),
            [
                ("http://10.0.0.9:1234/v1".to_string(), PickSource::Current),
                ("http://127.0.0.1:1234/v1".to_string(), PickSource::Default),
            ]
        );
        assert_eq!(
            ai.seeds_for(SettingId::AiModel),
            [("prism-ml/bonsai-27b".to_string(), PickSource::Current)]
        );
        assert!(ai.seeds_for(SettingId::AiApiKey).is_empty());
        assert!(ai.seeds_for(SettingId::AiReferer).is_empty());
    }

    #[test]
    fn pick_list_puts_recent_then_seeds_then_server_without_repeats() {
        let recent = vec!["b".to_string(), "a".to_string()];
        let seeds = vec![
            ("a".to_string(), PickSource::Current),
            ("c".to_string(), PickSource::Default),
            (" ".to_string(), PickSource::Current),
        ];
        let listed = vec!["c".to_string(), "d".to_string(), "b".to_string()];
        assert_eq!(
            pick_list(&recent, &seeds, &listed, ""),
            [
                ("b".to_string(), PickSource::Recent),
                ("a".to_string(), PickSource::Recent),
                ("c".to_string(), PickSource::Default),
                ("d".to_string(), PickSource::Server),
            ]
        );
        assert_eq!(
            pick_list(&recent, &seeds, &listed, "D"),
            [("d".to_string(), PickSource::Server)]
        );
        assert!(pick_list(&[], &[], &[], "").is_empty());
        assert_eq!(PickSource::Default.tag(), "default");
        assert_eq!(PickSource::Current.tag(), "current");
    }

    #[test]
    fn recent_lists_keep_ten_newest_first_without_repeats() {
        let mut ai = AiPrefs::default();
        for n in 0..12 {
            ai.model = format!("model-{n}");
            assert!(ai.remember_current());
        }
        assert!(!ai.remember_current(), "same value again changes nothing");
        ai.model = "model-5".into();
        assert!(ai.remember_current());
        let models = ai.recent_models();
        assert_eq!(models.len(), RECENT_LIMIT);
        assert_eq!(models[0], "model-5");
        assert_eq!(models[1], "model-11");
        assert_eq!(models.iter().filter(|m| *m == "model-5").count(), 1);
        assert!(!models.contains(&"model-0".to_string()));
        assert!(
            ai.recent_servers().is_empty(),
            "the default server is not typed"
        );
    }

    #[test]
    fn recent_models_belong_to_one_provider_and_server() {
        let mut ai = AiPrefs::default();
        ai.model = "qwen3:8b".into();
        ai.remember_current();
        ai.switch_provider(AiProvider::OpenRouter);
        assert!(ai.recent_models().is_empty());
        ai.model = "anthropic/claude-sonnet-4".into();
        ai.server = "https://openrouter.ai/api/v1/".into();
        ai.remember_current();
        assert_eq!(ai.recent_servers(), ["https://openrouter.ai/api/v1/"]);
        assert_eq!(ai.recent_models(), ["anthropic/claude-sonnet-4"]);
        ai.switch_provider(AiProvider::Ollama);
        assert_eq!(ai.recent_models(), ["qwen3:8b"]);
        ai.server = "http://10.0.0.2:11434/v1".into();
        assert!(
            ai.recent_models().is_empty(),
            "another server has its own models"
        );
        assert!(ai.forget_recent(SettingId::AiServer, "nothing") == false);
        let text = serde_json::to_string(&ai).unwrap();
        assert!(!text.contains("sk-"), "keys are never recent values");
        let back: AiPrefs = serde_json::from_str(&text).unwrap();
        assert_eq!(back.recent, ai.recent);
    }

    #[test]
    fn a_hand_edited_recent_list_is_tidied_on_load() {
        let text = r#"{"ai":{"recent":{"models":{"ollama http://127.0.0.1:11434/v1":["a","a","","b","c","d","e","f","g","h","i","j","k","l"]}}}}"#;
        let mut file: SettingsFile = serde_json::from_str(text).unwrap();
        file.sanitize();
        assert_eq!(
            file.ai.recent_models(),
            ["a", "b", "c", "d", "e", "f", "g", "h", "i", "j"]
        );
        assert_eq!(file.ai.recent.len(), RECENT_LIMIT);
        file.ai.reset(SettingId::AiClearRecent);
        assert!(file.ai.recent.is_empty());
        assert!(!file.to_pretty().contains("\"recent\""));
    }

    #[test]
    fn arguments_split_at_spaces_and_keep_quoted_ones_whole() {
        assert_eq!(split_args("").unwrap(), Vec::<String>::new());
        assert_eq!(split_args("  --stdio  ").unwrap(), ["--stdio"]);
        assert_eq!(
            split_args(r#"serve --log "C:\Program Files\x.log" 'a b' """#).unwrap(),
            ["serve", "--log", r"C:\Program Files\x.log", "a b", ""]
        );
        assert_eq!(
            split_args(r"--dir C:\tools").unwrap(),
            ["--dir", r"C:\tools"]
        );
        assert_eq!(
            split_args("--x \"open").unwrap_err(),
            "Arguments have an unclosed \""
        );
        let args = split_args(r#"a "b c" 'say "hi"' """#).unwrap();
        assert_eq!(split_args(&join_args(&args)).unwrap(), args);
    }

    #[test]
    fn extensions_and_lists_are_tidied() {
        assert_eq!(split_extensions(" .Zig, zon ZIG\t.zon"), ["zig", "zon"]);
        assert!(split_extensions(" , . ").is_empty());
        assert_eq!(
            split_list("build.zig, , .git,build.zig"),
            ["build.zig", ".git"]
        );
    }

    #[test]
    fn custom_server_names_are_checked() {
        let mut lsp = LspPrefs::default();
        assert_eq!(lsp.add_custom("").unwrap_err(), "A server needs a name");
        assert_eq!(
            lsp.add_custom("Gopls").unwrap_err(),
            "Gopls is a built-in server"
        );
        assert_eq!(lsp.add_custom("my-lsp"), Ok(0));
        assert_eq!(
            lsp.add_custom("MY-LSP").unwrap_err(),
            "A server named MY-LSP already exists"
        );
        assert!(lsp.add_custom(&"x".repeat(SERVER_NAME_MAX + 1)).is_err());
        assert!(lsp.add_custom("a\nb").is_err());
        lsp.set_server_enabled("my-lsp", false);
        assert_eq!(lsp.rename_custom(0, "other"), Ok(true));
        assert!(
            !lsp.server_enabled("other"),
            "the Off choice follows a rename"
        );
        assert_eq!(lsp.rename_custom(0, "other"), Ok(false));
        for n in 1..MAX_CUSTOM_SERVERS {
            lsp.add_custom(&format!("s{n}")).unwrap();
        }
        assert_eq!(
            lsp.add_custom("one-more").unwrap_err(),
            format!("At most {MAX_CUSTOM_SERVERS} custom servers")
        );
        assert_eq!(lsp.delete_custom(0).unwrap().name, "other");
        assert!(lsp.servers.is_empty(), "its Off entry goes with it");
    }

    #[test]
    fn language_servers_round_trip_and_an_older_file_loads() {
        let older = r#"{"lsp":{"enabled":true,"check_on_save":true,"format_on_save":false,"python":"basic"}}"#;
        let mut file: SettingsFile = serde_json::from_str(older).unwrap();
        assert!(file.sanitize().is_empty());
        assert_eq!(file.lsp, LspPrefs::default());
        let saved = file.to_pretty();
        assert!(!saved.contains("\"servers\""), "{saved}");
        assert!(!saved.contains("\"custom\""), "{saved}");

        file.lsp.set_server_enabled("pyright", false);
        file.lsp.add_custom("my-lsp").unwrap();
        file.lsp.custom[0].command = "my-lsp".into();
        file.lsp.custom[0].args = vec!["--stdio".into(), "a b".into()];
        file.lsp.custom[0].extensions = vec!["foo".into()];
        file.lsp.custom[0].root_markers = vec!["foo.toml".into()];
        let saved = file.to_pretty();
        let mut back: SettingsFile = serde_json::from_str(&saved).unwrap();
        assert!(back.sanitize().is_empty());
        assert_eq!(back.lsp, file.lsp);
        assert!(!back.lsp.server_enabled("pyright"));
        assert!(back.lsp.server_enabled("basedpyright"));

        let partial =
            r#"{"lsp":{"servers":{"zls":false},"custom":[{"name":"x","extensions":[".FOO"]}]}}"#;
        let mut file: SettingsFile = serde_json::from_str(partial).unwrap();
        assert!(file.sanitize().is_empty());
        assert!(file.lsp.enabled, "missing keys keep their defaults");
        assert!(!file.lsp.server_enabled("zls"));
        assert_eq!(file.lsp.custom[0].command, "");
        assert_eq!(file.lsp.custom[0].extensions, ["foo"]);
    }

    #[test]
    fn a_hand_edited_file_drops_custom_servers_it_cannot_use() {
        let text = r#"{"lsp":{"custom":[
            {"name":"ok","command":"ok","extensions":["ok"]},
            {"name":" ","command":"blank"},
            {"name":"gopls","command":"mine"},
            {"name":"OK","command":"again"}
        ]}}"#;
        let mut file: SettingsFile = serde_json::from_str(text).unwrap();
        let warnings = file.sanitize();
        assert_eq!(warnings.len(), 3, "{warnings:?}");
        assert_eq!(file.lsp.custom.len(), 1);
        assert_eq!(file.lsp.custom[0].name, "ok");
    }

    #[test]
    fn language_server_rows_are_hidden_while_the_language_server_is_off() {
        let section = sections()
            .iter()
            .position(|section| section.name == "Language servers")
            .unwrap();
        assert_eq!(
            sections()[section - 1].name,
            "Language",
            "Language servers comes right after Language"
        );
        let mut lsp = LspPrefs::default();
        let rows = |lsp: &LspPrefs| {
            sections()[section]
                .items
                .iter()
                .filter(|item| lsp.visible(item.id))
                .count()
        };
        let builtins = crate::lsp::registry::builtins().len();
        // Every built-in, Add server, and the six custom fields (the App hides
        // those until a custom server is being edited).
        assert_eq!(rows(&lsp), builtins + 1 + 6);
        lsp.add_custom("mine").unwrap();
        assert_eq!(rows(&lsp), builtins + 2 + 6);
        lsp.enabled = false;
        assert_eq!(rows(&lsp), 0);
        let shown = Page::shown_sections(|id| lsp.visible(id));
        assert!(!shown.contains(&section));

        // The section list skips the hidden section both ways.
        let mut page = Page::new();
        page.section = section - 1;
        page.move_cursor(1, |id| lsp.visible(id));
        assert_eq!(page.section, section + 1);
        page.move_cursor(-1, |id| lsp.visible(id));
        assert_eq!(page.section, section - 1);
        page.section = section;
        page.enter(|id| lsp.visible(id));
        assert!(!page.inside, "a hidden section does not open");
        page.settle(|id| lsp.visible(id));
        assert_eq!(page.section, section - 1);
    }
}
