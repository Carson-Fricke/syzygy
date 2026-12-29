//! Project instructions and skill bodies are scoped to the workspace.
//! Only the shared repository ontology uses the enclosing checkout root.
use runtime::workspace::{
    Workspace,
    project::{entries, file, front_matter, skill_files},
};
use runtime::{
    contracts::{
        MessageDirection,
        session::{MessageContent, SessionMessage},
    },
    engine::{
        Append, Delivery, Operation, ToolContext, ToolError, ToolOutcome, Window,
        configuration::{Declaration, RegisteredTool},
        ids, sources,
    },
};
use serde_json::{Map, Value, json};
use std::{
    collections::BTreeMap,
    path::{Path, PathBuf},
    sync::{Arc, LazyLock, RwLock},
};

pub const MEMORY: &str = ".claude/memory";

/// Store structured review data with the existing tool receipt. The
/// prompt needs only the count. Review text is never interpreted as a path.
pub fn review(_ctx: &ToolContext, args: &Map<String, Value>) -> Result<ToolOutcome, ToolError> {
    let count = args
        .get("findings")
        .and_then(Value::as_array)
        .ok_or("missing findings")?
        .len();
    let text = match count {
        0 => "No findings reported.".into(),
        1 => "1 finding reported.".into(),
        n => format!("{n} findings reported."),
    };
    Ok(ToolOutcome::ok(text).with_result(args.clone()))
}

pub fn extra() -> &'static Value {
    static EXTRA: std::sync::OnceLock<Value> = std::sync::OnceLock::new();
    EXTRA.get_or_init(|| serde_json::from_str(include_str!("extras.json")).expect("pinned tools"))
}

pub fn deferred(name: &str) -> bool {
    extra()[name]["defer_loading"] == true
}

/// Resolve only names in the immutable tool offer for this call.
pub fn search(ctx: &ToolContext, args: &Map<String, Value>) -> Result<ToolOutcome, ToolError> {
    use runtime::contracts::model::Part;
    let config = ctx.configuration().map_err(|err| err.to_string())?;
    let offer = config.last_request.ok_or("unrecorded tool search")?;
    let query = args
        .get("query")
        .and_then(Value::as_str)
        .ok_or("missing query")?
        .trim();
    let limit = super::count(args, "max_results").unwrap_or(5);
    let available = |s: &str| offer.tool_versions.iter().any(|(name, _)| name == s);
    let mut names = Vec::new();
    if let Some(requested) = query.strip_prefix("select:") {
        for name in requested.split(',').map(str::trim) {
            if available(name) && !names.contains(&name) {
                names.push(name)
            }
        }
    } else {
        let terms = query.to_lowercase();
        let mut ranked = Vec::new();
        for (name, _) in &offer.tool_versions {
            if !deferred(name) {
                continue;
            }
            let title = name.to_lowercase();
            let desc = extra()[name]["description"]
                .as_str()
                .unwrap_or("")
                .to_lowercase();
            let mut score = 0;
            for term in terms.split_whitespace() {
                let word = term.trim_start_matches('+');
                if word.is_empty() {
                    continue;
                }
                if title.contains(word) {
                    score += 100;
                } else if term.starts_with('+') {
                    score = 0;
                    break;
                }
                score += desc.matches(word).count().min(9);
            }
            if score > 0 {
                ranked.push((std::cmp::Reverse(score), name.as_str()));
            }
        }
        ranked.sort_unstable();
        names.extend(ranked.into_iter().take(limit).map(|(_, n)| n));
    }
    let mut outcome = ToolOutcome::ok("");
    for name in names {
        outcome = outcome.with_part(Part::ToolReference {
            name: name.to_owned(),
        });
    }
    if outcome.parts.is_empty() {
        return Ok(ToolOutcome::ok("No matching deferred tools found"));
    }
    Ok(outcome.with_append(note(
        ctx,
        MessageDirection::Incoming,
        "Tool loaded.".into(),
        Value::Null,
    )?))
}

fn rules(ws: &Workspace, dir: &Path, agents: bool) -> Vec<(PathBuf, String)> {
    let read = |names: &[&str]| {
        names
            .iter()
            .filter_map(|name| file(ws, &dir.join(name)))
            .collect::<Vec<_>>()
    };
    let claude = read(&["CLAUDE.md", ".claude/CLAUDE.md", "CLAUDE.local.md"]);
    if agents && claude.is_empty() {
        read(&["AGENTS.md", ".claude/AGENTS.md"])
    } else {
        claude
    }
}

/// Cache only compiled patterns. Read rules and their scope afresh so a
/// changed instruction or project boundary always takes effect immediately.
fn matches_rule(pattern: &str, name: &str) -> bool {
    static PATTERNS: LazyLock<RwLock<BTreeMap<String, Arc<globset::GlobMatcher>>>> =
        LazyLock::new(RwLock::default);
    let cached = PATTERNS
        .read()
        .unwrap_or_else(|e| e.into_inner())
        .get(pattern)
        .cloned();
    if let Some(matcher) = cached {
        return matcher.is_match(name);
    }
    let matcher = {
        let Ok(glob) = globset::GlobBuilder::new(pattern)
            .literal_separator(true)
            .build()
        else {
            return false;
        };
        let matcher = Arc::new(glob.compile_matcher());
        let mut cache = PATTERNS.write().unwrap_or_else(|e| e.into_inner());
        if cache.len() >= 128 {
            cache.clear();
        }
        cache.insert(pattern.to_owned(), Arc::clone(&matcher));
        matcher
    };
    matcher.is_match(name)
}

fn rule_files(ws: &Workspace, target: Option<&str>) -> Vec<(PathBuf, String)> {
    let Ok(dir) = ws.resolve(".claude/rules") else {
        return vec![];
    };
    ignore::WalkBuilder::new(dir)
        .standard_filters(false)
        .sort_by_file_path(Path::cmp)
        .build()
        .flatten()
        .filter(|e| e.path().extension().is_some_and(|ext| ext == "md"))
        .filter_map(|e| file(ws, e.path()))
        .filter_map(|(path, text)| {
            let (front, body) = front_matter(&text)?;
            let wanted = match (front.get("paths"), target) {
                (None, None) => true,
                (Some(globs), Some(name)) => {
                    let patterns = globs
                        .as_array()
                        .map(Vec::as_slice)
                        .unwrap_or(std::slice::from_ref(globs));
                    patterns
                        .iter()
                        .filter_map(Value::as_str)
                        .any(|glob| matches_rule(glob, name))
                }
                _ => false,
            };
            wanted.then(|| (path, body.to_owned()))
        })
        .collect()
}

pub fn instructions(ws: &Workspace) -> Option<String> {
    let mut files = rules(ws, ws.root(), true);
    files.extend(rule_files(ws, None));
    files.extend(crate::profiles::ownership(ws));
    let mut parts = files
        .into_iter()
        .map(|(path, text)| {
            format!(
                "Contents of {} (project instructions, checked into the codebase):\n\n{}",
                path.display(),
                text.trim_end()
            )
        })
        .collect::<Vec<_>>();
    if let Some((path, index)) = file(ws, &Path::new(MEMORY).join("MEMORY.md")) {
        let mut index = index.lines().take(200).collect::<Vec<_>>().join("\n");
        index.truncate(index.floor_char_boundary(25_000.min(index.len())));
        parts.push(format!(
            "Contents of {} (auto memory):\n\n{index}",
            path.display()
        ));
    }
    (!parts.is_empty()).then(|| format!("<system-reminder>\nCodebase and user instructions are shown below. Be sure to adhere to these instructions. IMPORTANT: These instructions OVERRIDE any default behavior and you MUST follow them exactly as written.\n\n{}\n</system-reminder>",parts.join("\n\n")))
}

/// Additional context commits in the same append as the successful tool call.
fn note(
    ctx: &ToolContext,
    direction: MessageDirection,
    text: String,
    data: Value,
) -> Result<Append, ToolError> {
    let content = MessageContent::new(text, sources::TOOL, None, None, Vec::new())
        .map_err(|e| e.to_string())?;
    let msg = SessionMessage::new(
        format!(
            "{}{direction:?}-{}-{}",
            ids::TOOL_CONTEXT,
            ctx.invocation,
            ctx.call_id
        ),
        direction,
        Arc::new(content),
        0,
    )
    .map_err(|e| e.to_string())?;
    Append::delivery(
        &ctx.conversation,
        &Delivery::new(msg, sources::TOOL).data(data),
    )
    .map_err(|e| e.to_string().into())
}

pub fn after_read(
    ws: &Workspace,
    ctx: &ToolContext,
    target: &str,
    outcome: ToolOutcome,
) -> Result<ToolOutcome, ToolError> {
    let Ok(path) = ws.resolve(target) else {
        return Ok(outcome);
    };
    let mut dirs = path
        .ancestors()
        .skip(1)
        .take_while(|d| *d != ws.root())
        .collect::<Vec<_>>();
    dirs.reverse();
    let mut files = rule_files(ws, Some(&ws.relative(&path)));
    if !dirs.is_empty() {
        let agents = rules(ws, ws.root(), false).is_empty();
        files.extend(dirs.into_iter().flat_map(|dir| rules(ws, dir, agents)));
    }
    if files.is_empty() {
        return Ok(outcome);
    }
    let history = ctx
        .engine
        .messages(&ctx.conversation, Window::default())
        .map_err(|e| e.to_string())?;
    let mut hooks = Vec::new();
    let mut reminders = Vec::new();
    for (file, text) in files {
        let name = file.display().to_string();
        if history.iter().any(|msg| {
            msg.data
                .get("project_rules")
                .and_then(Value::as_array)
                .is_some_and(|v| v.iter().any(|p| p == &name))
        }) {
            continue;
        }
        let body = format!("Contents of {name}:\n\n{text}");
        if file.file_name().is_some_and(|n| n == "AGENTS.md") {
            hooks.push((name, format!("tool.call hook additional context: {body}")));
        } else {
            reminders.push((
                name,
                format!("<system-reminder>\n{body}\n</system-reminder>"),
            ));
        }
    }
    let mut outcome = outcome;
    for (direction, items) in [
        (MessageDirection::Incoming, reminders),
        (MessageDirection::Instruction, hooks),
    ] {
        if items.is_empty() {
            continue;
        }
        let (loaded, notes): (Vec<_>, Vec<_>) = items.into_iter().unzip();
        outcome = outcome.with_append(note(
            ctx,
            direction,
            notes.join("\n\n"),
            json!({"project_rules":loaded}),
        )?);
    }
    Ok(outcome)
}

#[derive(Clone)]
struct Skill {
    dir: Option<PathBuf>,
    description: String,
    body: String,
}
impl Skill {
    fn expand(&self, args: &str) -> String {
        static PLACEHOLDERS: LazyLock<regex::Regex> = LazyLock::new(|| {
            regex::Regex::new(r"\$ARGUMENTS\[(\d+)\]|\$(\d+)|\$ARGUMENTS|\$\{CLAUDE_SKILL_DIR\}")
                .expect("skill variables")
        });
        let words = args.split_whitespace().collect::<Vec<_>>();
        let mut used = false;
        let mut text = PLACEHOLDERS
            .replace_all(&self.body, |c: &regex::Captures<'_>| {
                if &c[0] == "${CLAUDE_SKILL_DIR}" {
                    return self
                        .dir
                        .as_ref()
                        .map(|p| p.display().to_string())
                        .unwrap_or_default();
                }
                used = true;
                if &c[0] == "$ARGUMENTS" {
                    return args.to_owned();
                }
                c.get(1)
                    .or_else(|| c.get(2))
                    .and_then(|i| i.as_str().parse::<usize>().ok())
                    .and_then(|i| words.get(i))
                    .copied()
                    .unwrap_or("")
                    .to_string()
            })
            .into_owned();
        if !args.is_empty() && !used {
            text.push_str(&format!("\n\nARGUMENTS: {args}"))
        }
        text
    }
    fn parse(dir: Option<PathBuf>, text: &str) -> Self {
        let (meta, body) = front_matter(text).unwrap_or((Value::Null, text));
        Self::from_parts(dir, &meta, body)
    }
    fn from_parts(dir: Option<PathBuf>, meta: &Value, body: &str) -> Self {
        let description = meta
            .get("description")
            .and_then(Value::as_str)
            .unwrap_or_else(|| body.lines().next().unwrap_or(""))
            .trim()
            .to_owned();
        Skill {
            dir,
            description,
            body: body.to_owned(),
        }
    }
}

pub fn skills(
    ws: &Workspace,
    selected: &BTreeMap<String, String>,
    bundled: bool,
) -> Option<(String, RegisteredTool)> {
    static DEFAULTS: LazyLock<BTreeMap<String, Skill>> = LazyLock::new(|| {
        let defaults: BTreeMap<String, String> =
            serde_json::from_str(include_str!("../../skills/claude_code.json"))
                .expect("local skills");
        defaults
            .into_iter()
            .map(|(name, text)| (name, Skill::parse(None, &text)))
            .collect()
    });
    let mut skills = if bundled {
        DEFAULTS.clone()
    } else {
        BTreeMap::new()
    };
    for command in entries(ws, Path::new(".claude/commands")) {
        if command.extension().is_some_and(|e| e == "md")
            && let Some(name) = command.file_stem().and_then(|s| s.to_str())
            && let Some((path, text)) = file(ws, &command)
        {
            skills.insert(
                name.to_string(),
                Skill::parse(path.parent().map(Path::to_owned), &text),
            );
        }
    }
    for skill in skill_files(ws, Path::new(".claude/skills")) {
        let Some(folder) = skill.folder.to_str() else {
            continue;
        };
        let name = skill.metadata["name"].as_str().unwrap_or(folder);
        if skill.disabled() {
            skills.remove(name);
            continue;
        }
        skills.insert(
            name.to_owned(),
            Skill::from_parts(
                skill.path.parent().map(Path::to_owned),
                &skill.metadata,
                skill.body(),
            ),
        );
    }
    for (name, text) in selected {
        skills.insert(name.clone(), Skill::parse(None, text));
    }
    if skills.is_empty() {
        return None;
    }
    let list = skills
        .iter()
        .map(|(name, s)| format!("- {name}: {}", s.description))
        .collect::<Vec<_>>()
        .join("\n");
    static TOOL: LazyLock<Value> =
        LazyLock::new(|| serde_json::from_str(include_str!("skill.json")).expect("pinned Skill"));
    let tool = &*TOOL;
    let declaration = Declaration::Function {
        name: "Skill".into(),
        description: tool["description"].as_str().unwrap().into(),
        schema: tool["input_schema"].clone(),
        strict: false,
    };
    let handler = move |ctx: &ToolContext, args: &Map<String, Value>| {
        let name = super::string(args, "skill").ok_or("missing skill")?;
        let s = skills.get(name).ok_or("unknown skill")?;
        let args = args.get("args").and_then(Value::as_str).unwrap_or_default();
        let mut text = s
            .dir
            .as_ref()
            .map(|dir| format!("Base directory for this skill: {}\n\n", dir.display()))
            .unwrap_or_default();
        text.push_str(&s.expand(args));
        let append = note(ctx, MessageDirection::Incoming, text, Value::Null)?;
        Ok(ToolOutcome::ok(format!("Launching skill: {name}")).with_append(append))
    };
    Some((
        format!("The following skills are available for use with the Skill tool:\n\n{list}"),
        RegisteredTool {
            declaration,
            handler: Arc::new(handler),
            operation: Operation::Read,
        },
    ))
}
