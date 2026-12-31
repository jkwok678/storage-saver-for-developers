//! Strictly read-only CLI for inspecting developer disk usage and cleanup safety.

use std::ffi::OsString;
use std::io::{self, Write};
use std::path::{Path, PathBuf};
use std::process::ExitCode;

use serde::Serialize;
use storage_saver_core::dev::{
    DevEvidence, DevItem, DevItemKind, DevSafety, DevScanConfig, DevScanSnapshot, PathExplanation,
    explain_path, latest_dev_snapshot, scan_developer,
};

const VALID_KINDS: &[&str] = &[
    "worktree",
    "deps",
    "build",
    "scratch",
    "cache",
    "history",
    "temp",
    "protected",
];

const VALID_TOOLS: &[&str] = &[
    "claude",
    "codex",
    "antigravity",
    "opencode",
    "cursor",
    "t3",
    "pi",
    "xcode",
    "android",
    "flutter",
    "huggingface",
    "ollama",
    "jetbrains",
    "project",
    "system",
];

const DESTRUCTIVE_COMMANDS: &[&str] = &["trash", "delete", "rm", "remove", "clean"];

const READ_ONLY_DELETE_ERROR: &str = "storage-saver CLI is strictly read-only and never deletes files. Review and delete items manually in the Storage Saver app.";

const READ_ONLY_FOOTER: &str = "Read-only: storage-saver CLI never deletes files. Review and delete items manually in the Storage Saver app.";

#[derive(Debug, PartialEq, Eq)]
enum Command {
    Scan(ScanArgs),
    Explain(ExplainArgs),
    Help,
    ScanHelp,
    ExplainHelp,
    Version,
}

#[derive(Debug, Default, PartialEq, Eq)]
struct ScanArgs {
    json: bool,
    merged_only: bool,
    kinds: Vec<String>,
    tools: Vec<String>,
    roots: Vec<PathBuf>,
    old_session_days: Option<u64>,
    min_bytes: Option<u64>,
}

#[derive(Debug, PartialEq, Eq)]
struct ExplainArgs {
    path: String,
    json: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
struct ScanOutput {
    scanned_at: u64,
    filters: ScanFilters,
    count: usize,
    total_allocated_bytes: u64,
    total_reclaimable_bytes: u64,
    items: Vec<ScanOutputItem>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
struct ScanFilters {
    kinds: Vec<String>,
    tools: Vec<String>,
    merged_only: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
struct ScanOutputItem {
    id: String,
    group: String,
    verdict: String,
    kind: String,
    owner: String,
    title: String,
    subtitle: String,
    explanation: String,
    path: Option<String>,
    allocated_bytes: Option<u64>,
    reclaimable_bytes: u64,
    modified: Option<u64>,
    command: Option<String>,
    evidence: Option<DevEvidence>,
}

fn main() -> ExitCode {
    let args: Vec<OsString> = std::env::args_os().skip(1).collect();
    match run(&args) {
        Ok(()) => ExitCode::SUCCESS,
        Err((code, msg)) => {
            let _ = writeln!(io::stderr(), "{msg}");
            ExitCode::from(code)
        }
    }
}

fn run(args: &[OsString]) -> Result<(), (u8, String)> {
    let cmd = parse_args(args).map_err(|msg| (2, msg))?;
    match cmd {
        Command::Help => {
            print!("{}", main_usage());
            Ok(())
        }
        Command::ScanHelp => {
            print!("{}", scan_usage());
            Ok(())
        }
        Command::ExplainHelp => {
            print!("{}", explain_usage());
            Ok(())
        }
        Command::Version => {
            println!("storage-saver {}", env!("CARGO_PKG_VERSION"));
            Ok(())
        }
        Command::Scan(scan_args) => run_scan(&scan_args).map_err(|msg| (1, msg)),
        Command::Explain(explain_args) => run_explain(&explain_args).map_err(|msg| (1, msg)),
    }
}

fn parse_args(args: &[OsString]) -> Result<Command, String> {
    let Some(first) = args.first() else {
        return Err(format!("Missing command.\n\n{}", main_usage()));
    };
    let first = first.to_string_lossy();
    let rest = &args[1..];

    if DESTRUCTIVE_COMMANDS.contains(&first.to_ascii_lowercase().as_str()) {
        return Err(READ_ONLY_DELETE_ERROR.to_owned());
    }

    match first.as_ref() {
        "-h" | "--help" | "help" => Ok(Command::Help),
        "-V" | "--version" => Ok(Command::Version),
        "scan" => parse_scan_args(rest),
        "explain" => parse_explain_args(rest),
        other => Err(format!("Unknown command: {other}\n\n{}", main_usage())),
    }
}

fn parse_scan_args(args: &[OsString]) -> Result<Command, String> {
    let mut parsed = ScanArgs::default();
    let home = home_from_env();
    let cwd = std::env::current_dir().ok();
    let mut i = 0;

    while i < args.len() {
        let raw = args[i].to_string_lossy();
        if raw == "-h" || raw == "--help" {
            return Ok(Command::ScanHelp);
        } else if raw == "--json" {
            parsed.json = true;
            i += 1;
        } else if raw == "--merged" {
            parsed.merged_only = true;
            i += 1;
        } else if let Some(val) = take_flag_value(args, &mut i, "--kind")? {
            let values = parse_list_values(&val, "--kind", VALID_KINDS)?;
            push_unique(&mut parsed.kinds, values);
        } else if let Some(val) = take_flag_value(args, &mut i, "--tool")? {
            let values = parse_list_values(&val, "--tool", VALID_TOOLS)?;
            push_unique(&mut parsed.tools, values);
        } else if let Some(val) = take_flag_value(args, &mut i, "--root")? {
            if val.is_empty() {
                return Err("Option --root requires a non-empty directory path.".to_owned());
            }
            parsed
                .roots
                .push(expand_path(&val, home.as_deref(), cwd.as_deref()));
        } else if let Some(val) = take_flag_value(args, &mut i, "--old-session-days")? {
            let days = val.parse::<u64>().map_err(|_| {
                format!(
                    "Invalid value for --old-session-days: {val} (expected non-negative integer)"
                )
            })?;
            parsed.old_session_days = Some(days);
        } else if let Some(val) = take_flag_value(args, &mut i, "--min-bytes")? {
            let bytes = val.parse::<u64>().map_err(|_| {
                format!("Invalid value for --min-bytes: {val} (expected non-negative integer)")
            })?;
            parsed.min_bytes = Some(bytes);
        } else {
            return Err(format!("Unknown scan option: {raw}\n\n{}", scan_usage()));
        }
    }

    Ok(Command::Scan(parsed))
}

fn parse_explain_args(args: &[OsString]) -> Result<Command, String> {
    let mut json = false;
    let mut path: Option<String> = None;
    let mut positional_only = false;

    for arg in args {
        let raw = arg.to_string_lossy();
        if !positional_only {
            if raw == "--" {
                positional_only = true;
                continue;
            }
            if raw == "-h" || raw == "--help" {
                return Ok(Command::ExplainHelp);
            }
            if raw == "--json" {
                json = true;
                continue;
            }
            if raw.starts_with('-') && raw != "-" {
                return Err(format!(
                    "Unknown explain option: {raw}\n\n{}",
                    explain_usage()
                ));
            }
        }

        if path.is_some() {
            return Err(format!(
                "Unexpected extra argument for explain: {raw}\n\n{}",
                explain_usage()
            ));
        }
        if raw.is_empty() {
            return Err("Path argument for explain must not be empty.".to_owned());
        }
        path = Some(raw.into_owned());
    }

    let Some(path) = path else {
        return Err(format!(
            "Missing <PATH> argument for explain.\n\n{}",
            explain_usage()
        ));
    };

    Ok(Command::Explain(ExplainArgs { path, json }))
}

fn take_flag_value(
    args: &[OsString],
    index: &mut usize,
    flag: &str,
) -> Result<Option<String>, String> {
    let current = args[*index].to_string_lossy();
    if current == flag {
        let Some(next) = args.get(*index + 1) else {
            return Err(format!("Option {flag} requires a value."));
        };
        *index += 2;
        return Ok(Some(next.to_string_lossy().into_owned()));
    }
    if let Some(rest) = current.strip_prefix(flag).and_then(|s| s.strip_prefix('=')) {
        *index += 1;
        return Ok(Some(rest.to_owned()));
    }
    Ok(None)
}

fn parse_list_values(raw: &str, flag: &str, valid: &[&str]) -> Result<Vec<String>, String> {
    if raw.is_empty() {
        return Err(format!(
            "Option {flag} requires a value. Valid values: {}",
            valid.join(", ")
        ));
    }

    let mut out = Vec::new();
    for part in raw.split(',') {
        let value = part.trim().to_ascii_lowercase();
        if value.is_empty() || !valid.contains(&value.as_str()) {
            return Err(format!(
                "Invalid value `{}` for {flag}. Valid values: {}",
                part.trim(),
                valid.join(", ")
            ));
        }
        out.push(value);
    }
    Ok(out)
}

fn push_unique(target: &mut Vec<String>, values: Vec<String>) {
    for value in values {
        if !target.contains(&value) {
            target.push(value);
        }
    }
}

fn run_scan(args: &ScanArgs) -> Result<(), String> {
    let mut config = DevScanConfig {
        extra_project_roots: args.roots.clone(),
        ..Default::default()
    };
    if let Some(days) = args.old_session_days {
        config.old_session_days = days;
    }
    if let Some(min_bytes) = args.min_bytes {
        config.temp_min_bytes = min_bytes;
    }

    scan_developer(&config, |_| true)?;
    let snapshot = latest_dev_snapshot().unwrap_or(DevScanSnapshot {
        items: Vec::new(),
        scanned_at: 0,
    });
    let output = build_scan_output(snapshot, &args.kinds, &args.tools, args.merged_only);

    if args.json {
        let json = serde_json::to_string_pretty(&output)
            .map_err(|err| format!("Failed to serialize scan output: {err}"))?;
        println!("{json}");
    } else {
        print!("{}", format_scan_human(&output));
    }
    Ok(())
}

fn run_explain(args: &ExplainArgs) -> Result<(), String> {
    let home = home_from_env();
    let cwd = std::env::current_dir().ok();
    let path = expand_path(&args.path, home.as_deref(), cwd.as_deref());
    let explanation = explain_path(&path);

    if args.json {
        let json = serde_json::to_string_pretty(&explanation)
            .map_err(|err| format!("Failed to serialize path explanation: {err}"))?;
        println!("{json}");
    } else {
        print!("{}", format_explain_human(&explanation));
    }
    Ok(())
}

fn build_scan_output(
    snapshot: DevScanSnapshot,
    kinds: &[String],
    tools: &[String],
    merged_only: bool,
) -> ScanOutput {
    let mut items: Vec<ScanOutputItem> = snapshot
        .items
        .into_iter()
        .map(to_scan_output_item)
        .filter(|item| kinds.is_empty() || kinds.contains(&item.kind))
        .filter(|item| tools.is_empty() || tools.contains(&item.owner))
        .filter(|item| {
            !merged_only
                || item
                    .evidence
                    .as_ref()
                    .is_some_and(|e| e.merged_into.is_some() || e.upstream_gone == Some(true))
        })
        .collect();

    items.sort_by(|a, b| {
        b.allocated_bytes
            .cmp(&a.allocated_bytes)
            .then_with(|| a.title.cmp(&b.title))
    });

    let total_allocated_bytes = items.iter().filter_map(|i| i.allocated_bytes).sum();
    let total_reclaimable_bytes = items.iter().map(|i| i.reclaimable_bytes).sum();
    let count = items.len();

    ScanOutput {
        scanned_at: snapshot.scanned_at,
        filters: ScanFilters {
            kinds: kinds.to_vec(),
            tools: tools.to_vec(),
            merged_only,
        },
        count,
        total_allocated_bytes,
        total_reclaimable_bytes,
        items,
    }
}

fn to_scan_output_item(item: DevItem) -> ScanOutputItem {
    let kind = classify_kind(&item).to_owned();
    let owner = classify_owner(&item).to_owned();
    let reclaimable_bytes = item.reclaimable.conservative_bytes().unwrap_or(0);

    ScanOutputItem {
        id: item.id,
        group: item.group.id().to_owned(),
        verdict: item.safety.verdict_slug().to_owned(),
        kind,
        owner,
        title: item.title,
        subtitle: item.subtitle,
        explanation: item.explanation,
        path: item.path,
        allocated_bytes: item.allocated_bytes,
        reclaimable_bytes,
        modified: item.modified,
        command: item.command,
        evidence: item.evidence,
    }
}

fn classify_kind(item: &DevItem) -> &'static str {
    match item.kind {
        DevItemKind::GitWorktree => "worktree",
        DevItemKind::ClaudeTempSession { .. } => "scratch",
        DevItemKind::ProjectArtifact => {
            let leaf = item
                .path
                .as_deref()
                .and_then(|p| Path::new(p).file_name())
                .and_then(|n| n.to_str())
                .unwrap_or("");
            if matches!(leaf, "node_modules" | ".venv" | "venv" | "Pods") {
                "deps"
            } else {
                "build"
            }
        }
        DevItemKind::PackageCache | DevItemKind::AiToolCache => "cache",
        DevItemKind::AiToolHistory => {
            if item.path.as_deref().is_some_and(is_under_t3_scratch) {
                "scratch"
            } else {
                "history"
            }
        }
        DevItemKind::TempEntry => {
            if item.safety == DevSafety::Safe {
                "cache"
            } else {
                "temp"
            }
        }
        DevItemKind::AiToolKeep => "protected",
    }
}

fn is_under_t3_scratch(path: &str) -> bool {
    let normalized = path.replace('\\', "/");
    let lower = normalized.to_ascii_lowercase();
    lower.contains("/.t3/scratch/") || lower.ends_with("/.t3/scratch")
}

fn classify_owner(item: &DevItem) -> &'static str {
    if let Some(owner) = item
        .evidence
        .as_ref()
        .and_then(|e| e.owner.as_deref())
        .and_then(normalize_owner)
    {
        return owner;
    }

    match item.kind {
        DevItemKind::ClaudeTempSession { .. } => "claude",
        DevItemKind::ProjectArtifact => "project",
        DevItemKind::GitWorktree => item
            .path
            .as_deref()
            .and_then(infer_owner_from_path)
            .unwrap_or("project"),
        DevItemKind::PackageCache
        | DevItemKind::AiToolCache
        | DevItemKind::AiToolHistory
        | DevItemKind::AiToolKeep
        | DevItemKind::TempEntry => item
            .path
            .as_deref()
            .and_then(infer_owner_from_path)
            .or_else(|| infer_owner_from_title(&item.title))
            .unwrap_or("system"),
    }
}

fn normalize_owner(raw: &str) -> Option<&'static str> {
    let lower = raw.trim().to_ascii_lowercase();
    match lower.as_str() {
        "claude" => Some("claude"),
        "codex" => Some("codex"),
        "antigravity" => Some("antigravity"),
        "opencode" => Some("opencode"),
        "cursor" => Some("cursor"),
        "t3" => Some("t3"),
        "pi" => Some("pi"),
        "xcode" => Some("xcode"),
        "android" => Some("android"),
        "flutter" => Some("flutter"),
        "huggingface" => Some("huggingface"),
        "ollama" => Some("ollama"),
        "jetbrains" => Some("jetbrains"),
        "project" => Some("project"),
        "system" => Some("system"),
        _ => None,
    }
}

fn infer_owner_from_path(path: &str) -> Option<&'static str> {
    let lower = path.replace('\\', "/").to_ascii_lowercase();
    if lower.contains("/.claude/")
        || lower.ends_with("/.claude")
        || lower.contains("/application support/claude/")
        || lower.ends_with("/application support/claude")
        || lower.contains("/claude-")
    {
        Some("claude")
    } else if lower.contains("/.codex/") || lower.ends_with("/.codex") {
        Some("codex")
    } else if lower.contains("/antigravity") || lower.contains("/.gemini/antigravity") {
        Some("antigravity")
    } else if lower.contains("/opencode/")
        || lower.ends_with("/opencode")
        || lower.contains("/.opencode/")
    {
        Some("opencode")
    } else if lower.contains("/.cursor/")
        || lower.ends_with("/.cursor")
        || lower.contains("/application support/cursor/")
    {
        Some("cursor")
    } else if lower.contains("/.t3/") || lower.ends_with("/.t3") || lower.contains("/t3code") {
        Some("t3")
    } else if lower.contains("/.pi/") || lower.ends_with("/.pi") {
        Some("pi")
    } else {
        None
    }
}

fn infer_owner_from_title(title: &str) -> Option<&'static str> {
    let lower = title.to_ascii_lowercase();
    if lower.starts_with("claude") {
        Some("claude")
    } else if lower.starts_with("codex") {
        Some("codex")
    } else if lower.starts_with("antigravity") {
        Some("antigravity")
    } else if lower.starts_with("opencode") {
        Some("opencode")
    } else if lower.starts_with("cursor") {
        Some("cursor")
    } else if lower.starts_with("t3 ") || lower.starts_with("t3code") {
        Some("t3")
    } else if lower.starts_with("pi ") {
        Some("pi")
    } else {
        None
    }
}

fn home_from_env() -> Option<PathBuf> {
    std::env::var_os("HOME")
        .filter(|v| !v.is_empty())
        .or_else(|| std::env::var_os("USERPROFILE").filter(|v| !v.is_empty()))
        .map(PathBuf::from)
}

fn expand_path(raw: &str, home: Option<&Path>, cwd: Option<&Path>) -> PathBuf {
    let expanded = if raw == "~" {
        home.map(Path::to_path_buf)
            .unwrap_or_else(|| PathBuf::from(raw))
    } else if let Some(rest) = raw.strip_prefix("~/").or_else(|| raw.strip_prefix("~\\")) {
        if let Some(home) = home {
            if rest.is_empty() {
                home.to_path_buf()
            } else {
                home.join(rest)
            }
        } else {
            PathBuf::from(raw)
        }
    } else {
        PathBuf::from(raw)
    };

    let joined = if expanded.is_relative()
        && let Some(cwd) = cwd
    {
        if expanded == Path::new(".") {
            cwd.to_path_buf()
        } else {
            cwd.join(expanded)
        }
    } else {
        expanded
    };

    let mut clean = PathBuf::new();
    for component in joined.components() {
        if component != std::path::Component::CurDir {
            clean.push(component.as_os_str());
        }
    }
    if clean.as_os_str().is_empty() {
        joined
    } else {
        clean
    }
}

fn format_scan_human(output: &ScanOutput) -> String {
    let mut out = String::new();
    if output.items.is_empty() {
        out.push_str("No matching developer cleanup items found.\n\n");
    } else {
        for item in &output.items {
            let size = item
                .allocated_bytes
                .map(format_bytes)
                .unwrap_or_else(|| "unknown".to_owned());
            out.push_str(&format!(
                "[{}] {:>9}  {}/{}  {}\n",
                item.verdict, size, item.kind, item.owner, item.title
            ));
            if let Some(path) = &item.path {
                out.push_str(&format!("  path: {path}\n"));
            }
            if let Some(ev) = item.evidence.as_ref() {
                let mut status = Vec::new();
                if let Some(merged_into) = ev.merged_into.as_deref().filter(|s| !s.is_empty()) {
                    status.push(format!("merged into {merged_into}"));
                }
                if ev.upstream_gone == Some(true) {
                    status.push("remote branch gone".to_owned());
                }
                if let Some(action) = ev.suggested_action.as_deref().filter(|s| !s.is_empty()) {
                    status.push(format!("suggested: {action}"));
                }
                if !status.is_empty() {
                    out.push_str(&format!("  status: {}\n", status.join(", ")));
                }
            }
            if let Some(cmd) = &item.command {
                out.push_str(&format!("  command: {cmd}\n"));
            } else if let Some(reason) = item.evidence.as_ref().and_then(|e| e.reasons.first()) {
                out.push_str(&format!("  reason: {reason}\n"));
            } else if !item.explanation.is_empty() {
                out.push_str(&format!("  reason: {}\n", item.explanation));
            }
        }
        out.push('\n');
    }

    out.push_str(&format!(
        "Total: {} items | allocated: {} | reclaimable: {}\n",
        output.count,
        format_bytes(output.total_allocated_bytes),
        format_bytes(output.total_reclaimable_bytes)
    ));
    out.push_str(READ_ONLY_FOOTER);
    out.push('\n');
    out
}

fn format_explain_human(exp: &PathExplanation) -> String {
    let mut out = String::new();
    out.push_str(&format!("Path: {}\n", exp.path));
    out.push_str(&format!(
        "Exists: {}\n",
        if exp.exists { "yes" } else { "no" }
    ));
    out.push_str(&format!("Verdict: {}\n", exp.verdict));
    out.push_str(&format!("Kind: {}\n", exp.kind));
    if let Some(owner) = &exp.owner {
        out.push_str(&format!("Owner: {owner}\n"));
    }
    if let Some(project) = &exp.project {
        let status = match exp.project_exists {
            Some(true) => " (exists)",
            Some(false) => " (missing)",
            None => "",
        };
        out.push_str(&format!("Project: {project}{status}\n"));
    }
    if let Some(state) = &exp.state {
        out.push_str(&format!("State: {state}\n"));
    }
    if let Some(branch) = exp.branch.as_deref().filter(|s| !s.is_empty()) {
        out.push_str(&format!("Branch: {branch}\n"));
    }
    if let Some(merged_into) = exp.merged_into.as_deref().filter(|s| !s.is_empty()) {
        out.push_str(&format!("Merged into: {merged_into}\n"));
    }
    if let Some(gone) = exp.upstream_gone {
        out.push_str(&format!(
            "Upstream: {}\n",
            if gone { "gone" } else { "active" }
        ));
    }
    if let Some(action) = exp.suggested_action.as_deref().filter(|s| !s.is_empty()) {
        out.push_str(&format!("Suggested: {action}\n"));
    }
    out.push_str(&format!(
        "In use: {}\n",
        if exp.in_use { "yes" } else { "no" }
    ));
    match exp.allocated_bytes {
        Some(bytes) => out.push_str(&format!(
            "Allocated: {} ({bytes} bytes)\n",
            format_bytes(bytes)
        )),
        None => out.push_str("Allocated: unknown\n"),
    }
    out.push_str(&format!(
        "Rebuildable: {} ({} bytes)\n",
        format_bytes(exp.rebuildable_bytes),
        exp.rebuildable_bytes
    ));
    out.push_str(&format!("Original files: {}\n", exp.original_file_count));
    if let Some(cmd) = &exp.command {
        out.push_str(&format!("Command: {cmd}\n"));
    }
    if !exp.reasons.is_empty() {
        out.push_str("Reasons:\n");
        for reason in &exp.reasons {
            out.push_str(&format!("  - {reason}\n"));
        }
    }
    if !exp.safe_parts.is_empty() {
        out.push_str("Safe parts:\n");
        for part in &exp.safe_parts {
            out.push_str(&format!("  - {part}\n"));
        }
    }
    out.push('\n');
    out.push_str(READ_ONLY_FOOTER);
    out.push('\n');
    out
}

fn format_bytes(bytes: u64) -> String {
    const KIB: f64 = 1024.0;
    const MIB: f64 = 1024.0 * KIB;
    const GIB: f64 = 1024.0 * MIB;
    const TIB: f64 = 1024.0 * GIB;

    let b = bytes as f64;
    if bytes >= 1024_u64.pow(4) {
        format!("{:.1} TiB", b / TIB)
    } else if bytes >= 1024_u64.pow(3) {
        format!("{:.1} GiB", b / GIB)
    } else if bytes >= 1024_u64.pow(2) {
        format!("{:.1} MiB", b / MIB)
    } else if bytes >= 1024 {
        format!("{:.1} KiB", b / KIB)
    } else {
        format!("{bytes} B")
    }
}

fn main_usage() -> String {
    "\
storage-saver - strictly read-only CLI for developer cleanup inspection

USAGE:
    storage-saver scan [OPTIONS]
    storage-saver explain <PATH> [--json]
    storage-saver --help | -h
    storage-saver --version | -V

COMMANDS:
    scan       Scan developer temp files, project artifacts, caches, and AI tools
               (supports --merged to list only merged or remote-gone checkouts)
    explain    Fast single-path safety explanation without running a full scan

NOTE:
    This CLI is strictly read-only and never deletes files.
    Review and delete items manually in the Storage Saver app.
"
    .to_owned()
}

fn scan_usage() -> String {
    format!(
        "\
USAGE:
    storage-saver scan [OPTIONS]

OPTIONS:
    --json                     Output machine-readable JSON
    --merged                   Only show items whose branch is merged or remote branch is gone
    --kind <KIND>              Filter by kind (repeatable, comma-separated)
                               Valid: {}
    --tool <TOOL>              Filter by owner/tool (repeatable, comma-separated)
                               Valid: {}
    --root <DIR>               Extra project root to scan (repeatable)
    --old-session-days <N>     Age threshold for old sessions in days (default: 30)
    --min-bytes <N>            Minimum temp entry size in bytes (default: 1048576)
    -h, --help                 Show this help message

NOTE:
    This CLI is strictly read-only and never deletes files.
",
        VALID_KINDS.join(", "),
        VALID_TOOLS.join(", ")
    )
}

fn explain_usage() -> String {
    "\
USAGE:
    storage-saver explain <PATH> [--json]

OPTIONS:
    --json      Output machine-readable JSON (PathExplanation)
    -h, --help  Show this help message

NOTE:
    This CLI is strictly read-only and never deletes files.
"
    .to_owned()
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;
    use std::time::{SystemTime, UNIX_EPOCH};
    use storage_saver_core::dev::{DevGroup, ReclaimableSize};

    fn os_args(items: &[&str]) -> Vec<OsString> {
        items.iter().map(OsString::from).collect()
    }

    #[allow(clippy::too_many_arguments)]
    fn make_item(
        id: &str,
        group: DevGroup,
        kind: DevItemKind,
        safety: DevSafety,
        title: &str,
        path: Option<&str>,
        allocated_bytes: Option<u64>,
        reclaimable: ReclaimableSize,
        owner: Option<&str>,
    ) -> DevItem {
        let evidence = owner.map(|o| DevEvidence {
            owner: Some(o.to_owned()),
            reasons: vec!["test reason".to_owned()],
            ..Default::default()
        });
        DevItem {
            id: id.to_owned(),
            group,
            kind,
            title: title.to_owned(),
            subtitle: String::new(),
            explanation: "explanation".to_owned(),
            path: path.map(str::to_owned),
            safety,
            command: None,
            allocated_bytes,
            reclaimable,
            modified: Some(1_700_000_000),
            evidence,
        }
    }

    fn make_temp_dir(label: &str) -> PathBuf {
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let dir = std::env::temp_dir().join(format!(
            "storage-saver-cli-test-{label}-{}-{nanos}",
            std::process::id()
        ));
        fs::create_dir_all(&dir).unwrap();
        dir
    }

    #[test]
    fn rejects_destructive_commands_with_exit_2() {
        for cmd in ["trash", "delete", "rm", "remove", "clean", "RM", "Delete"] {
            let err = run(&os_args(&[cmd, "/tmp/foo"])).unwrap_err();
            assert_eq!(err.0, 2, "expected exit code 2 for {cmd}");
            assert!(
                err.1.contains("strictly read-only") && err.1.contains("never deletes files"),
                "unexpected message for {cmd}: {}",
                err.1
            );
        }
    }

    #[test]
    fn parses_scan_args_with_repeatable_and_csv_filters() {
        let alpha = std::env::temp_dir().join("alpha");
        let beta = std::env::temp_dir().join("beta");
        let alpha_str = alpha.to_string_lossy().into_owned();
        let beta_arg = format!("--root={}", beta.display());
        let cmd = parse_args(&os_args(&[
            "scan",
            "--json",
            "--merged",
            "--kind",
            "cache,deps",
            "--kind=build",
            "--kind",
            "cache",
            "--tool",
            "claude,Codex",
            "--tool=t3",
            "--root",
            &alpha_str,
            &beta_arg,
            "--old-session-days",
            "14",
            "--min-bytes=2048",
        ]))
        .unwrap();

        assert_eq!(
            cmd,
            Command::Scan(ScanArgs {
                json: true,
                merged_only: true,
                kinds: vec!["cache".into(), "deps".into(), "build".into()],
                tools: vec!["claude".into(), "codex".into(), "t3".into()],
                roots: vec![alpha, beta],
                old_session_days: Some(14),
                min_bytes: Some(2048),
            })
        );
    }

    #[test]
    fn rejects_invalid_scan_kind_and_tool() {
        let err = parse_args(&os_args(&["scan", "--kind", "bogus"])).unwrap_err();
        assert!(err.contains("Invalid value `bogus` for --kind"));

        let err = parse_args(&os_args(&["scan", "--kind", "cache,"])).unwrap_err();
        assert!(err.contains("Invalid value `` for --kind"));

        let err = parse_args(&os_args(&["scan", "--tool", "unknown_ai"])).unwrap_err();
        assert!(err.contains("Invalid value `unknown_ai` for --tool"));

        let err = parse_args(&os_args(&["scan", "--old-session-days", "abc"])).unwrap_err();
        assert!(err.contains("Invalid value for --old-session-days"));

        let mobile = parse_args(&os_args(&["scan", "--tool", "xcode,android,flutter"])).unwrap();
        assert_eq!(
            mobile,
            Command::Scan(ScanArgs {
                tools: vec!["xcode".into(), "android".into(), "flutter".into()],
                ..ScanArgs::default()
            })
        );

        let err = parse_args(&os_args(&["scan", "--min-bytes", "-1"])).unwrap_err();
        assert!(err.contains("Invalid value for --min-bytes"));
    }

    #[test]
    fn parses_explain_args_and_rejects_missing_path() {
        assert_eq!(
            parse_args(&os_args(&["explain", "~/Downloads", "--json"])).unwrap(),
            Command::Explain(ExplainArgs {
                path: "~/Downloads".into(),
                json: true,
            })
        );

        assert_eq!(
            parse_args(&os_args(&["explain", "--json", "/tmp/x"])).unwrap(),
            Command::Explain(ExplainArgs {
                path: "/tmp/x".into(),
                json: true,
            })
        );

        assert_eq!(
            parse_args(&os_args(&["explain", "--", "-weird-name"])).unwrap(),
            Command::Explain(ExplainArgs {
                path: "-weird-name".into(),
                json: false,
            })
        );

        let err = parse_args(&os_args(&["explain"])).unwrap_err();
        assert!(err.contains("Missing <PATH>"));

        let err = parse_args(&os_args(&["explain", "--json"])).unwrap_err();
        assert!(err.contains("Missing <PATH>"));

        let err = parse_args(&os_args(&["explain", "/a", "/b"])).unwrap_err();
        assert!(err.contains("Unexpected extra argument"));
    }

    #[test]
    fn expands_tilde_and_relative_paths() {
        let home = Path::new("/Users/tester");
        let cwd = Path::new("/work/repo");

        assert_eq!(
            expand_path("~/foo/bar", Some(home), Some(cwd)),
            PathBuf::from("/Users/tester/foo/bar")
        );
        assert_eq!(
            expand_path("~", Some(home), Some(cwd)),
            PathBuf::from("/Users/tester")
        );
        assert_eq!(
            expand_path("relative/dir", Some(home), Some(cwd)),
            PathBuf::from("/work/repo/relative/dir")
        );
        assert_eq!(
            expand_path(".", Some(home), Some(cwd)),
            PathBuf::from("/work/repo")
        );
        assert_eq!(
            expand_path("/abs/path", Some(home), Some(cwd)),
            PathBuf::from("/abs/path")
        );
    }

    #[test]
    fn classifies_kinds_and_owners_accurately() {
        let cases = vec![
            (
                make_item(
                    "1",
                    DevGroup::Projects,
                    DevItemKind::GitWorktree,
                    DevSafety::Command,
                    "wt",
                    Some("/Users/a/.codex/worktrees/wt"),
                    Some(10),
                    ReclaimableSize::NotApplicable,
                    None,
                ),
                "worktree",
                "codex",
            ),
            (
                make_item(
                    "2",
                    DevGroup::Projects,
                    DevItemKind::ProjectArtifact,
                    DevSafety::Safe,
                    "deps",
                    Some("/proj/node_modules"),
                    Some(20),
                    ReclaimableSize::AtLeast(20),
                    None,
                ),
                "deps",
                "project",
            ),
            (
                make_item(
                    "3",
                    DevGroup::Projects,
                    DevItemKind::ProjectArtifact,
                    DevSafety::Safe,
                    "venv",
                    Some("/proj/.venv"),
                    Some(20),
                    ReclaimableSize::AtLeast(20),
                    Some("project"),
                ),
                "deps",
                "project",
            ),
            (
                make_item(
                    "4",
                    DevGroup::Projects,
                    DevItemKind::ProjectArtifact,
                    DevSafety::Safe,
                    "target",
                    Some("/proj/target"),
                    Some(30),
                    ReclaimableSize::AtLeast(30),
                    None,
                ),
                "build",
                "project",
            ),
            (
                make_item(
                    "5",
                    DevGroup::TempFiles,
                    DevItemKind::ClaudeTempSession {
                        session_id: "abc".into(),
                    },
                    DevSafety::Review,
                    "Claude session",
                    Some("/tmp/claude-501/proj/abc"),
                    Some(40),
                    ReclaimableSize::UpTo(15),
                    Some("claude"),
                ),
                "scratch",
                "claude",
            ),
            (
                make_item(
                    "6",
                    DevGroup::AiTools,
                    DevItemKind::AiToolHistory,
                    DevSafety::Review,
                    "T3 scratch",
                    Some("/Users/a/.t3/scratch/item"),
                    Some(50),
                    ReclaimableSize::NotApplicable,
                    Some("t3"),
                ),
                "scratch",
                "t3",
            ),
            (
                make_item(
                    "7",
                    DevGroup::AiTools,
                    DevItemKind::AiToolHistory,
                    DevSafety::Review,
                    "Cursor history",
                    Some("/Users/a/.cursor/history"),
                    Some(60),
                    ReclaimableSize::NotApplicable,
                    None,
                ),
                "history",
                "cursor",
            ),
            (
                make_item(
                    "8",
                    DevGroup::TempFiles,
                    DevItemKind::TempEntry,
                    DevSafety::Safe,
                    "Safe temp cache",
                    Some("/tmp/cache-dir"),
                    Some(70),
                    ReclaimableSize::AtLeast(70),
                    None,
                ),
                "cache",
                "system",
            ),
            (
                make_item(
                    "9",
                    DevGroup::TempFiles,
                    DevItemKind::TempEntry,
                    DevSafety::Review,
                    "Misc temp",
                    Some("/tmp/misc"),
                    Some(80),
                    ReclaimableSize::NotApplicable,
                    None,
                ),
                "temp",
                "system",
            ),
            (
                make_item(
                    "10",
                    DevGroup::AiTools,
                    DevItemKind::AiToolKeep,
                    DevSafety::Keep,
                    "Sign-ins and settings",
                    None,
                    None,
                    ReclaimableSize::NotApplicable,
                    None,
                ),
                "protected",
                "system",
            ),
            (
                make_item(
                    "11",
                    DevGroup::PackageCaches,
                    DevItemKind::PackageCache,
                    DevSafety::Safe,
                    "T3 Code updater",
                    Some("/Users/a/Library/Caches/t3code-updater"),
                    Some(90),
                    ReclaimableSize::AtLeast(90),
                    None,
                ),
                "cache",
                "t3",
            ),
            (
                make_item(
                    "12",
                    DevGroup::AiTools,
                    DevItemKind::AiToolCache,
                    DevSafety::Safe,
                    "Antigravity cache",
                    Some("/Users/a/.gemini/antigravity/cache"),
                    Some(100),
                    ReclaimableSize::AtLeast(100),
                    Some("antigravity"),
                ),
                "cache",
                "antigravity",
            ),
            (
                make_item(
                    "13",
                    DevGroup::AiTools,
                    DevItemKind::AiToolHistory,
                    DevSafety::Review,
                    "Pi session",
                    Some("/Users/a/.pi/sessions/s1"),
                    Some(110),
                    ReclaimableSize::NotApplicable,
                    Some("pi"),
                ),
                "history",
                "pi",
            ),
            (
                make_item(
                    "14",
                    DevGroup::AiTools,
                    DevItemKind::AiToolCache,
                    DevSafety::Safe,
                    "OpenCode cache",
                    Some("/Users/a/.cache/opencode"),
                    Some(120),
                    ReclaimableSize::AtLeast(120),
                    Some("opencode"),
                ),
                "cache",
                "opencode",
            ),
        ];

        for (item, expected_kind, expected_owner) in cases {
            assert_eq!(
                classify_kind(&item),
                expected_kind,
                "kind for {}",
                item.title
            );
            assert_eq!(
                classify_owner(&item),
                expected_owner,
                "owner for {}",
                item.title
            );
        }
    }

    #[test]
    fn builds_filtered_sorted_scan_json() {
        let snapshot = DevScanSnapshot {
            scanned_at: 1_700_000_000,
            items: vec![
                make_item(
                    "a",
                    DevGroup::TempFiles,
                    DevItemKind::ClaudeTempSession {
                        session_id: "s1".into(),
                    },
                    DevSafety::Review,
                    "Beta session",
                    Some("/tmp/claude-501/proj/s1"),
                    Some(500),
                    ReclaimableSize::UpTo(200),
                    Some("claude"),
                ),
                make_item(
                    "b",
                    DevGroup::TempFiles,
                    DevItemKind::ClaudeTempSession {
                        session_id: "s2".into(),
                    },
                    DevSafety::Safe,
                    "Alpha session",
                    Some("/tmp/claude-501/proj/s2"),
                    Some(500),
                    ReclaimableSize::AtLeast(500),
                    Some("claude"),
                ),
                make_item(
                    "c",
                    DevGroup::Projects,
                    DevItemKind::ProjectArtifact,
                    DevSafety::Safe,
                    "Huge target",
                    Some("/repo/target"),
                    Some(5_000),
                    ReclaimableSize::AtLeast(5_000),
                    Some("project"),
                ),
                make_item(
                    "d",
                    DevGroup::AiTools,
                    DevItemKind::AiToolKeep,
                    DevSafety::Keep,
                    "Protected",
                    None,
                    None,
                    ReclaimableSize::NotApplicable,
                    Some("claude"),
                ),
            ],
        };

        let output = build_scan_output(
            snapshot,
            &["scratch".to_owned(), "protected".to_owned()],
            &["claude".to_owned()],
            false,
        );
        assert_eq!(output.count, 3);
        assert_eq!(output.total_allocated_bytes, 1_000);
        assert_eq!(output.total_reclaimable_bytes, 700);
        assert_eq!(
            output
                .items
                .iter()
                .map(|i| i.title.as_str())
                .collect::<Vec<_>>(),
            vec!["Alpha session", "Beta session", "Protected"]
        );

        let human_scan = format_scan_human(&output);
        assert!(human_scan.contains("[safe]"));
        assert!(human_scan.contains("Alpha session"));
        assert!(human_scan.contains("Total: 3 items"));
        assert!(human_scan.contains("never deletes files"));

        let val: serde_json::Value = serde_json::to_value(&output).unwrap();
        assert_eq!(val["scanned_at"], 1_700_000_000);
        assert_eq!(
            val["filters"]["kinds"],
            serde_json::json!(["scratch", "protected"])
        );
        assert_eq!(val["filters"]["tools"], serde_json::json!(["claude"]));
        assert_eq!(val["filters"]["merged_only"], false);
        assert_eq!(val["items"][0]["verdict"], "safe");
        assert_eq!(val["items"][0]["kind"], "scratch");
        assert_eq!(val["items"][0]["owner"], "claude");
        assert_eq!(val["items"][0]["command"], serde_json::Value::Null);
        assert_eq!(val["items"][0]["reclaimable_bytes"], 500);
        assert_eq!(val["items"][2]["allocated_bytes"], serde_json::Value::Null);
        assert_eq!(val["items"][2]["reclaimable_bytes"], 0);
    }

    #[test]
    fn filters_merged_only_and_renders_merge_fields_in_human_output() {
        let mut merged_wt = make_item(
            "wt-merged",
            DevGroup::Projects,
            DevItemKind::GitWorktree,
            DevSafety::Command,
            "Merged worktree",
            Some("/tmp/wt-merged"),
            Some(2_000),
            ReclaimableSize::UpTo(2_000),
            Some("codex"),
        );
        merged_wt.evidence = Some(DevEvidence {
            owner: Some("codex".into()),
            branch: Some("feat/done".into()),
            merged_into: Some("origin/main".into()),
            upstream_gone: Some(true),
            suggested_action: Some("remove_worktree".into()),
            ..Default::default()
        });

        let mut gone_wt = make_item(
            "wt-gone",
            DevGroup::Projects,
            DevItemKind::GitWorktree,
            DevSafety::Review,
            "Remote gone worktree",
            Some("/tmp/wt-gone"),
            Some(1_500),
            ReclaimableSize::UpTo(1_500),
            Some("claude"),
        );
        gone_wt.evidence = Some(DevEvidence {
            owner: Some("claude".into()),
            branch: Some("feat/abandoned".into()),
            upstream_gone: Some(true),
            suggested_action: Some("review".into()),
            ..Default::default()
        });

        let mut active_wt = make_item(
            "wt-active",
            DevGroup::Projects,
            DevItemKind::GitWorktree,
            DevSafety::Review,
            "Active worktree",
            Some("/tmp/wt-active"),
            Some(3_000),
            ReclaimableSize::NotApplicable,
            Some("project"),
        );
        active_wt.evidence = Some(DevEvidence {
            owner: Some("project".into()),
            branch: Some("feat/wip".into()),
            upstream_gone: Some(false),
            suggested_action: Some("keep".into()),
            ..Default::default()
        });

        let plain = make_item(
            "plain",
            DevGroup::TempFiles,
            DevItemKind::TempEntry,
            DevSafety::Review,
            "Plain temp",
            Some("/tmp/plain"),
            Some(4_000),
            ReclaimableSize::NotApplicable,
            None,
        );

        let snapshot = DevScanSnapshot {
            scanned_at: 1_700_000_001,
            items: vec![active_wt, merged_wt, plain, gone_wt],
        };

        let output = build_scan_output(snapshot, &[], &[], true);
        assert_eq!(output.count, 2);
        assert!(output.filters.merged_only);
        assert_eq!(
            output
                .items
                .iter()
                .map(|i| i.title.as_str())
                .collect::<Vec<_>>(),
            vec!["Merged worktree", "Remote gone worktree"]
        );

        let val: serde_json::Value = serde_json::to_value(&output).unwrap();
        assert_eq!(val["filters"]["merged_only"], true);
        assert_eq!(val["items"][0]["evidence"]["branch"], "feat/done");
        assert_eq!(val["items"][0]["evidence"]["merged_into"], "origin/main");
        assert_eq!(val["items"][0]["evidence"]["upstream_gone"], true);
        assert_eq!(
            val["items"][0]["evidence"]["suggested_action"],
            "remove_worktree"
        );

        let human_scan = format_scan_human(&output);
        assert!(human_scan.contains(
            "  status: merged into origin/main, remote branch gone, suggested: remove_worktree"
        ));
        assert!(human_scan.contains("  status: remote branch gone, suggested: review"));

        let exp = PathExplanation {
            path: "/tmp/wt-merged".into(),
            exists: true,
            verdict: "command".into(),
            kind: "worktree".into(),
            owner: Some("codex".into()),
            project: Some("repo".into()),
            project_exists: Some(true),
            state: Some("clean".into()),
            in_use: false,
            branch: Some("feat/done".into()),
            merged_into: Some("origin/main".into()),
            upstream_gone: Some(true),
            suggested_action: Some("remove_worktree".into()),
            allocated_bytes: Some(2_000),
            rebuildable_bytes: 0,
            original_file_count: 0,
            reasons: vec!["Branch merged".into()],
            safe_parts: Vec::new(),
            command: Some("git worktree remove /tmp/wt-merged".into()),
        };
        let human_explain = format_explain_human(&exp);
        assert!(human_explain.contains("Branch: feat/done\n"));
        assert!(human_explain.contains("Merged into: origin/main\n"));
        assert!(human_explain.contains("Upstream: gone\n"));
        assert!(human_explain.contains("Suggested: remove_worktree\n"));

        let mut active_exp = exp;
        active_exp.upstream_gone = Some(false);
        assert!(format_explain_human(&active_exp).contains("Upstream: active\n"));
    }

    #[test]
    fn explain_json_works_for_missing_and_fixture_paths() {
        let dir = make_temp_dir("explain");
        let missing = dir.join("does-not-exist");

        let missing_exp = explain_path(&missing);
        let missing_json: serde_json::Value =
            serde_json::from_str(&serde_json::to_string_pretty(&missing_exp).unwrap()).unwrap();
        assert_eq!(missing_json["exists"], false);
        assert_eq!(missing_json["verdict"], "keep");
        assert_eq!(missing_json["kind"], "unknown");
        assert!(!missing_json["reasons"].as_array().unwrap().is_empty());

        let human = format_explain_human(&missing_exp);
        assert!(human.contains("Exists: no"));
        assert!(human.contains("Verdict: keep"));
        assert!(human.contains("never deletes files"));

        let proj = dir.join("demo-app");
        let node_modules = proj.join("node_modules");
        fs::create_dir_all(&node_modules).unwrap();
        fs::write(proj.join("package.json"), r#"{"name":"demo-app"}"#).unwrap();
        fs::write(proj.join("package-lock.json"), "{}").unwrap();
        fs::write(node_modules.join("pkg.js"), vec![0u8; 4096]).unwrap();

        let nm_now = explain_path(&node_modules);
        let nm_now_json: serde_json::Value =
            serde_json::from_str(&serde_json::to_string_pretty(&nm_now).unwrap()).unwrap();
        assert_eq!(nm_now_json["exists"], true);
        assert_eq!(nm_now_json["kind"], "deps");
        assert_eq!(nm_now_json["owner"], "project");
        assert_eq!(nm_now_json["verdict"], "in_use");
        assert_eq!(nm_now_json["in_use"], true);

        let mut future_env = storage_saver_core::dev::DevEnv::current();
        future_env.now_secs = future_env.now_secs.saturating_add(3600);
        let nm_exp = storage_saver_core::dev::explain_path_with(
            &node_modules,
            &future_env,
            &DevScanConfig::default(),
        );
        let nm_json: serde_json::Value =
            serde_json::from_str(&serde_json::to_string_pretty(&nm_exp).unwrap()).unwrap();
        assert_eq!(nm_json["exists"], true);
        assert_eq!(nm_json["kind"], "deps");
        assert_eq!(nm_json["owner"], "project");
        assert_eq!(nm_json["verdict"], "safe");
        assert!(nm_json["rebuildable_bytes"].as_u64().unwrap() > 0);

        let _ = fs::remove_dir_all(&dir);
    }
}
