//! `run`: saves what was done in a tab as a flow, replays it, and continues it from the step where
//! it stopped (docs/V02_BLUEPRINT.md §4.2).

use super::*;
use backend_trait::RawLayoutFrame;
use extractor::{page_texts, same, Target, TargetRole};
use serde_json::{json, Map, Value};
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

/// How long a step waits for its control and then for its result, unless it says `wait_s`.
const WAIT_S: f64 = 5.0;
/// The same for a step that may be left out, which every run without it has to sit through.
const OPTIONAL_WAIT_S: f64 = 1.5;
const POLL: Duration = Duration::from_millis(150);
/// A shorter value can be part of any text, so it only stands for a text that is all of it.
const MIN_PART_CHARS: usize = 3;
const MIN_MASK_CHARS: usize = 6;
const IDLE_RUN_MS: u64 = 15 * 60 * 1000;
/// How many of the last actions of a tab can be saved.
const MAX_RECENT: usize = 200;

type Args = BTreeMap<String, String>;

/// One call of `run`: exactly one of `save`, `name` and `run_id` says which kind.
#[derive(Debug, Default, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct RunRequest {
    save: Option<String>,
    to: Option<usize>,
    params: Map<String, Value>,
    repeatable: Vec<usize>,
    optional: Vec<usize>,

    name: Option<String>,
    args: Map<String, Value>,

    run_id: Option<String>,
    patch: Option<Patch>,
    dismiss: Option<Target>,
    approval_token: Option<String>,

    tab_id: Option<String>,
    from: Option<usize>,
}

#[derive(Debug, Default, Deserialize)]
#[serde(default, deny_unknown_fields)]
struct Patch {
    /// Only the fields that change.
    target: Option<Map<String, Value>>,
    expect: Option<String>,
    wait_s: Option<f64>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Flow {
    schema_version: u32,
    name: String,
    /// The only site it runs on.
    origin: String,
    #[serde(default)]
    params: BTreeMap<String, Param>,
    steps: Vec<Step>,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Param {
    /// Read from the environment, see `secret_var`.
    #[serde(default, skip_serializing_if = "is_false")]
    secret: bool,
}

fn is_false(b: &bool) -> bool {
    !b
}

/// An op of `page_act`, or `handoff`, and how a run treats it.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Step {
    op: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    url: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    target: Option<Target>,
    #[serde(skip_serializing_if = "Option::is_none")]
    value: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    checked: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    key: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    dx_px: Option<f64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    dy_px: Option<f64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    dialog: Option<String>,
    /// Sent at most once.
    #[serde(default, skip_serializing_if = "is_false")]
    commit: bool,
    /// Never a `commit`.
    #[serde(default, skip_serializing_if = "is_false")]
    repeatable: bool,
    /// Left out if its control is not there.
    #[serde(default, skip_serializing_if = "is_false")]
    optional: bool,
    /// A whole text of the page that shows that the step has worked.
    #[serde(skip_serializing_if = "Option::is_none")]
    expect: Option<String>,
    /// What the page has to say, as whole words, before a `commit`.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    readback: Vec<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    wait_s: Option<f64>,
}

impl Step {
    /// Clicks are commits unless they only open something. A file that lost its `commit` mark is no
    /// reason to send a payment twice.
    fn is_commit(&self) -> bool {
        let role = self.target.as_ref().map(|t| t.role);
        let risky_link = role == Some(TargetRole::Link)
            && self.target.as_ref().is_some_and(|t| {
                let l = t.label.to_ascii_lowercase();
                [
                    "delete",
                    "remove",
                    "pay",
                    "checkout",
                    "confirm",
                    "submit",
                    "purchase",
                    "subscribe",
                    "charge",
                    "approve",
                    "cancel",
                    "revoke",
                    "transfer",
                    "sign out",
                    "log out",
                ]
                .iter()
                .any(|p| l.contains(p))
            });
        let opens = matches!(role, Some(TargetRole::Tab))
            || (role == Some(TargetRole::Link) && !risky_link);
        let presses = match (self.op.as_str(), self.key.as_deref()) {
            ("click", _) => !opens,
            (_, Some("Enter" | "Return")) => true,
            // Without a target it goes to whatever has the focus.
            (_, Some("Space" | " ")) => matches!(role, None | Some(TargetRole::Button)),
            _ => false,
        };
        !self.repeatable && (self.commit || presses)
    }

    fn is_in_row(&self) -> bool {
        let row = self.target.as_ref().and_then(|t| t.row.as_ref());
        row.is_some_and(|row| !row.is_empty())
    }

    /// Whether one of these parameters is in it.
    fn has_any(&self, names: &Args) -> bool {
        names_any(&json!(self), names)
    }

    fn wait(&self) -> Duration {
        let default = if self.optional {
            OPTIONAL_WAIT_S
        } else {
            WAIT_S
        };
        Duration::from_secs_f64(self.wait_s.unwrap_or(default).clamp(0.0, 120.0))
    }

    /// The step with every `{{name}}` replaced.
    fn filled(&self, args: &Args) -> Result<Step, String> {
        let mut step = json!(self);
        for (field, value) in step.as_object_mut().into_iter().flatten() {
            fill_all(value, args, field == "url")?;
        }
        serde_json::from_value(step).map_err(|e| e.to_string())
    }

    fn op(&self) -> Result<ActionOp, String> {
        let mut op = json!({"op": self.op, "url": self.url, "target": self.target,
            "value": self.value, "checked": self.checked, "key": self.key, "dialog": self.dialog});
        for (axis, px) in [("dx_px", self.dx_px), ("dy_px", self.dy_px)] {
            if let Some(px) = px {
                op[axis] = json!(px);
            }
        }
        serde_json::from_value(op).map_err(|e| e.to_string())
    }
}

/// What a run leaves on disk, so that nothing is sent twice after a crash. Gone once it is done.
#[derive(Debug, Clone, Serialize, Deserialize)]
struct Record {
    run_id: String,
    flow: String,
    args: Args,
    /// The step to do next, counted from 1.
    next: usize,
    done: Vec<usize>,
    /// The `commit` steps that were sent, or were about to be.
    commits: Vec<usize>,
    /// Whether the next step may have reached the page.
    sent: bool,
}

/// Parses a `RunRequest` from raw JSON, stripping top-level explicit `null` optional fields
/// so SDKs or MCP clients that serialize `null` for unset optional fields deserialize cleanly.
pub fn parse_run_request(mut val: Value) -> Result<RunRequest, String> {
    if let Some(obj) = val.as_object_mut() {
        obj.retain(|_, v| !v.is_null());
    }
    serde_json::from_value(val).map_err(|e| e.to_string())
}

/// Removes a run ledger file ONLY if it has no committed steps (safe cleanup on idle reap/eviction).
pub(super) fn remove_uncommitted_run_record(runs: &Path, run_id: &str) {
    let file = record_file(runs, run_id);
    if let Ok(text) = std::fs::read_to_string(&file) {
        if let Ok(record) = serde_json::from_str::<Record>(&text) {
            if record.commits.is_empty() {
                let _ = std::fs::remove_file(&file);
            }
        }
    }
}

/// Reaps stale uncommitted run files that are no longer tracked by any open tab and are older than
/// `max_age` so abandoned runs from closed tabs never accumulate indefinitely on disk while
/// immediate `tab_lost` queries still succeed.
pub(super) fn prune_stale_uncommitted_run_records(
    runs: &Path,
    active_run_ids: &std::collections::HashSet<String>,
    max_age: Duration,
) {
    let Ok(entries) = std::fs::read_dir(runs) else {
        return;
    };
    let now = SystemTime::now();
    for entry in entries.flatten() {
        let path = entry.path();
        let Some(name) = path.file_name().and_then(|s| s.to_str()) else {
            continue;
        };
        let Some(run_id) = name.strip_suffix(".json") else {
            continue;
        };
        if name.starts_with('.') || active_run_ids.contains(run_id) {
            continue;
        }
        let stale = entry
            .metadata()
            .ok()
            .and_then(|m| m.modified().ok())
            .and_then(|mt| now.duration_since(mt).ok())
            .is_some_and(|age| age >= max_age);
        if !stale {
            continue;
        }
        if let Ok(text) = std::fs::read_to_string(&path) {
            if let Ok(record) = serde_json::from_str::<Record>(&text) {
                if record.commits.is_empty() {
                    let _ = std::fs::remove_file(&path);
                }
            }
        }
    }
}

/// Where a run that is not done goes on.
pub(super) struct OpenRun {
    pub(super) tab_id: String,
    flow: String,
    args: Args,
    in_flight: bool,
}

/// A field that was set.
struct SetField {
    target: Target,
    /// The page it is on, without query and fragment.
    page: String,
    held: Option<String>,
    typed: Option<String>,
}

pub(super) struct LastRun {
    record: Record,
    flow: Flow,
    /// The file as it was read or last written.
    text: String,
    secrets: Args,
    own_tab: bool,
    document: Option<String>,
    /// What the page said before the last `commit`, or when a step stopped before it was done.
    before: Vec<String>,
    /// Fields that were set since the last `commit`.
    set: Vec<SetField>,
    skipped: Vec<usize>,
    /// A changed step that is stored when it has worked.
    unsaved: Option<usize>,
    /// The target of the next step before it was changed.
    old_target: Option<Target>,
    /// What a person says about a `commit` without a visible result.
    happened: Option<bool>,
}

impl LastRun {
    fn args(&self) -> Args {
        let mut args = self.record.args.clone();
        args.extend(self.secrets.clone());
        args
    }

    fn current_step(&self) -> Result<&Step, String> {
        self.record
            .next
            .checked_sub(1)
            .and_then(|i| self.flow.steps.get(i))
            .ok_or_else(|| {
                format!(
                    "run step {} out of range (flow has {} steps)",
                    self.record.next,
                    self.flow.steps.len()
                )
            })
    }

    /// The step whose fate only a person can tell, plus `(run_id, step)` for form binding.
    pub(super) fn question_meta(&self) -> Option<(String, String, usize)> {
        let step = self.current_step().ok()?;
        let n = self.record.next;
        let label = step.target.as_ref().map_or("", |t| t.label.as_str());
        (self.record.sent && step.is_commit() && self.happened.is_none()).then(|| {
            (
                format!("Step {n}, {} {label:?}", step.op),
                self.record.run_id.clone(),
                n,
            )
        })
    }

    /// The step whose fate only a person can tell.
    pub(super) fn question(&self) -> Option<String> {
        self.question_meta().map(|(text, _, _)| text)
    }
}

struct Stop {
    sent: bool,
    reason: String,
    more: Vec<(&'static str, Value)>,
}

impl Stop {
    fn before(reason: impl Into<String>) -> Self {
        Self {
            sent: false,
            reason: reason.into(),
            more: Vec::new(),
        }
    }
}

/// Where the text of a value begins at byte `i`, whether it is there as words of its own: `B-1` is
/// not in `B-10`, `A.B-1` or `B-1-2`, but it is in `$B-1.`
fn is_word(text: &str, i: usize, value: &str) -> bool {
    let free = |mut chars: Box<dyn Iterator<Item = char> + '_>| match chars.next() {
        Some(c) if c.is_alphanumeric() => false,
        Some('-' | '.' | ',' | '/' | '_') => !chars.next().is_some_and(char::is_alphanumeric),
        _ => true,
    };
    text[i..].starts_with(value)
        && free(Box::new(text[..i].chars().rev()))
        && free(Box::new(text[i + value.len()..].chars()))
}

fn count(texts: &[String], text: &str) -> usize {
    texts.iter().filter(|t| same(t, text)).count()
}

/// Whether the page says the value. A short one is in many texts by chance.
fn says(text: &str, value: &str) -> bool {
    text == value || value.chars().count() >= MIN_PART_CHARS && has_word(text, value)
}

fn names_any(said: &Value, names: &Args) -> bool {
    let said = said.to_string();
    names
        .keys()
        .any(|name| said.contains(&format!("{{{{{name}}}}}")))
}

/// The page without what a filter or a tab changes in its address.
fn page_of(url: &str) -> &str {
    url.split(['?', '#']).next().unwrap_or(url)
}

/// The environment variable of a secret. Uses a double underscore (`__`) between site and field
/// name so hostname dots/ports cannot collide with field names, and requires HTTPS for non-loopback
/// origins.
fn secret_var(origin: &str, name: &str) -> Result<String, String> {
    let parsed =
        url::Url::parse(origin).map_err(|e| format!("invalid flow origin `{origin}`: {e}"))?;
    let host = parsed.host_str().unwrap_or_default().to_ascii_lowercase();
    let is_loopback = matches!(host.as_str(), "localhost" | "127.0.0.1" | "[::1]" | "::1");
    if parsed.scheme() != "https" && !(parsed.scheme() == "http" && is_loopback) {
        return Err(format!(
            "secret `{name}` requires an https origin (got `{origin}`)"
        ));
    }
    if host.contains('_') {
        return Err(format!(
            "secret `{name}` cannot bind to hostname containing `_` (`{origin}`)"
        ));
    }
    let port = parsed.port().map(|p| format!("_{p}")).unwrap_or_default();
    let host = host.replace(|c: char| !c.is_ascii_alphanumeric(), "_");
    Ok(format!("SWE_SECRET_{host}{port}__{name}").to_uppercase())
}

fn has_word(text: &str, value: &str) -> bool {
    let mut places = text.char_indices().map(|(i, _)| i);
    !value.is_empty() && places.any(|i| is_word(text, i, value))
}

/// Puts `{{name}}` in place of each value.
fn lift(text: &str, args: &Args) -> String {
    let mut args: Vec<_> = args.iter().filter(|(_, v)| !v.is_empty()).collect();
    args.sort_by_key(|(_, v)| std::cmp::Reverse(v.len()));
    let long = |v: &str| v.chars().count() >= MIN_PART_CHARS;
    let (mut out, mut i) = (String::new(), 0);
    while let Some(c) = text[i..].chars().next() {
        let fits = |v: &str| (long(v) || text == v) && is_word(text, i, v);
        match args.iter().find(|(_, v)| fits(v)) {
            Some((name, value)) => {
                out += &format!("{{{{{name}}}}}");
                i += value.len();
            }
            None => {
                out.push(c);
                i += c.len_utf8();
            }
        }
    }
    out
}

fn lift_target(target: &mut Target, args: &Args) {
    let cells = target.row.iter_mut().flat_map(|row| row.values_mut());
    let texts = [&mut target.label].into_iter().chain(&mut target.under);
    for text in texts.chain(cells) {
        *text = lift(text, args);
    }
}

/// Replaces every `{{name}}` once, so that a value cannot bring in another one.
fn fill(text: &str, args: &Args, in_url: bool) -> Result<String, String> {
    let (mut out, mut rest) = (String::new(), text);
    while let Some((before, after)) = rest.split_once("{{") {
        let (name, after) = after.split_once("}}").ok_or("`{{` without `}}`")?;
        let value = args.get(name);
        let value = value.ok_or_else(|| format!("`{{{{{name}}}}}` is no parameter"))?;
        out += before;
        out += &if in_url {
            encode(value)?
        } else {
            value.clone()
        };
        rest = after;
    }
    Ok(out + rest)
}

fn fill_all(value: &mut Value, args: &Args, in_url: bool) -> Result<(), String> {
    match value {
        Value::String(text) => *text = fill(text, args, in_url)?,
        Value::Array(all) => {
            for v in all {
                fill_all(v, args, in_url)?;
            }
        }
        Value::Object(all) => {
            for v in all.values_mut() {
                fill_all(v, args, in_url)?;
            }
        }
        _ => {}
    }
    Ok(())
}

/// A value as one path segment or query value, so that it cannot lead to another page.
fn encode(value: &str) -> Result<String, String> {
    if matches!(value, "" | "." | "..") {
        return Err(format!("{value:?} cannot be part of an address"));
    }
    let keep = |b: u8| b.is_ascii_alphanumeric() || b"-_.~".contains(&b);
    let part = |b: u8| match keep(b) {
        true => char::from(b).to_string(),
        false => format!("%{b:02X}"),
    };
    Ok(value.bytes().map(part).collect())
}

fn decode(part: &str) -> String {
    let pair = format!("v={}", part.replace('+', "%2B"));
    let mut pairs = url::form_urlencoded::parse(pair.as_bytes());
    pairs
        .next()
        .map(|(_, v)| v.into_owned())
        .unwrap_or_default()
}

/// `lift` for whole path segments and query values. The site and the first segment stay.
fn lift_url(url: &str, args: &Args) -> String {
    let named = |part: &str| {
        let is = |(_, value): &(&String, &String)| !value.is_empty() && **value == decode(part);
        args.iter()
            .find(is)
            .map(|(name, _)| format!("{{{{{name}}}}}"))
    };
    let (rest, fragment) = url
        .split_once('#')
        .map_or((url, None), |(u, f)| (u, Some(f)));
    let (path, query) = rest
        .split_once('?')
        .map_or((rest, None), |(p, q)| (p, Some(q)));
    // `https:`, ``, the host, the first segment.
    let segments = path.split('/').enumerate();
    let segments = segments.map(|(i, s)| named(s).filter(|_| i > 3).unwrap_or(s.into()));
    let mut out = segments.collect::<Vec<String>>().join("/");
    if let Some(query) = query {
        let pairs = query.split('&').map(|pair| match pair.split_once('=') {
            Some((key, value)) => {
                let value = named(&value.replace('+', "%20")).unwrap_or(value.into());
                format!("{key}={value}")
            }
            None => pair.into(),
        });
        out += &format!("?{}", pairs.collect::<Vec<String>>().join("&"));
    }
    match fragment {
        Some(fragment) => format!("{out}#{fragment}"),
        None => out,
    }
}

/// Of what is new on the page, the text that shows best that a step has worked: headings come first
/// in `after`, and a number that is no parameter will be another one next time.
/// The status of a row can be new although another row says the same.
fn result_text(
    before: &[String],
    after: &[String],
    params: &Args,
    secrets: &[String],
    in_row: bool,
) -> Option<String> {
    let is_new = |text: &&String| match count(before, text) {
        0 => !secrets.iter().any(|s| text.contains(s)),
        n => in_row && count(after, text) > n,
    };
    let fresh: Vec<String> = after
        .iter()
        .filter(is_new)
        .map(|t| lift(t, params))
        .collect();
    let is_steady = |text: &&String| {
        let outside = text
            .split("{{")
            .map(|t| t.split_once("}}").map_or(t, |(_, t)| t));
        !outside
            .into_iter()
            .any(|t| t.contains(|c: char| c.is_ascii_digit()))
    };
    fresh.iter().find(is_steady).or(fresh.first()).cloned()
}

fn origin_of(url: &str) -> Result<String, String> {
    let parsed = url::Url::parse(url).map_err(|e| format!("{url}: {e}"))?;
    if matches!(parsed.scheme(), "http" | "https") {
        // `origin().ascii_serialization()` strips userinfo (`user:pass@`) and normalizes default ports.
        Ok(parsed.origin().ascii_serialization())
    } else {
        Ok(parsed[..url::Position::BeforePath].to_string())
    }
}

fn is_name(name: &str) -> bool {
    let fits = |c: char| c.is_ascii_alphanumeric() || c == '_';
    !name.is_empty() && name.len() <= 64 && name.chars().all(fits)
}

fn texts_of(given: &Map<String, Value>) -> Result<Args, String> {
    let text = |(name, value): (&String, &Value)| {
        if !is_name(name) {
            return Err(format!("`{name}`: use letters, digits and `_`"));
        }
        match value {
            Value::String(s) => Ok((name.clone(), s.clone())),
            Value::Number(_) | Value::Bool(_) => Ok((name.clone(), value.to_string())),
            _ => Err(format!("`{name}` has to be a text")),
        }
    };
    given.iter().map(text).collect()
}

/// Two names with one value: what is on the page could be either.
fn twins(args: &Args) -> Option<(&String, &String)> {
    let mut seen = BTreeMap::new();
    let mut names = args.iter();
    names.find_map(|(name, value)| seen.insert(value, name).map(|first| (first, name)))
}

/// Writes the file in one go, so that a crash leaves the old one.
fn write_whole(path: &Path, text: &str) -> Result<(), String> {
    let failed = |e: std::io::Error| format!("cannot write {}: {e}", path.display());
    let dir = path.parent().unwrap_or(Path::new("."));
    std::fs::create_dir_all(dir).map_err(failed)?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        if let Some(grandparent) = dir.parent() {
            if !grandparent.as_os_str().is_empty()
                && grandparent.file_name().is_some()
                && dir
                    .file_name()
                    .and_then(|s| s.to_str())
                    .is_some_and(|n| matches!(n, "runs" | "flows"))
            {
                let _ =
                    std::fs::set_permissions(grandparent, std::fs::Permissions::from_mode(0o700));
            }
        }
        let _ = std::fs::set_permissions(dir, std::fs::Permissions::from_mode(0o700));
    }
    let stem = path.file_name().and_then(|s| s.to_str()).unwrap_or("file");
    let new = dir.join(format!(".{stem}.{}.tmp", uuid::Uuid::new_v4().simple()));
    let mut opts = std::fs::OpenOptions::new();
    opts.write(true).create_new(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        opts.mode(0o600);
    }
    let mut file = opts.open(&new).map_err(failed)?;
    if let Err(e) =
        std::io::Write::write_all(&mut file, text.as_bytes()).and_then(|_| file.sync_all())
    {
        drop(file);
        let _ = std::fs::remove_file(&new);
        return Err(failed(e));
    }
    drop(file);
    if let Err(e) = std::fs::rename(&new, path) {
        let _ = std::fs::remove_file(&new);
        return Err(failed(e));
    }
    #[cfg(unix)]
    if let Ok(dir_file) = std::fs::File::open(dir) {
        let _ = dir_file.sync_all();
    }
    Ok(())
}

/// Turns what was done in a tab into a flow, and gives the number of the action that each step was.
/// `after` is what the page says now.
fn make_flow(
    name: &str,
    recent: &[DoneStep],
    after: &[String],
    req: &RunRequest,
    secrets: &[String],
) -> Result<(Flow, Vec<Option<usize>>), String> {
    let (from, to) = (req.from.unwrap_or(1), req.to.unwrap_or(recent.len()));
    if from == 0 || from > to || to > recent.len() {
        return Err(format!("the tab has actions 1 to {}", recent.len()));
    }
    let given = texts_of(&req.params)?;
    if let Some((a, b)) = twins(&given) {
        return Err(format!(
            "`{a}` and `{b}` have the same value, so they cannot be told apart. Do the task once \
             with different values"
        ));
    }
    let mut params: BTreeMap<String, Param> = BTreeMap::new();
    params.extend(given.keys().map(|name| (name.clone(), Param::default())));
    let first = &recent[from - 1];
    let mut steps = Vec::new();
    let mut numbers = Vec::new();
    // A page that asks to sign in only does so when nobody is signed in.
    let is_handoff = |i: usize| {
        recent[..to]
            .get(i)
            .is_some_and(|did| did.op["op"] == "handoff")
    };
    if first.op["op"] != "navigate" {
        numbers.push(None);
        steps.push(Step {
            op: "navigate".into(),
            url: Some(lift_url(&first.url, &given)),
            expect: result_text(&[], &first.before, &given, secrets, false)
                .filter(|_| !is_handoff(from - 1)),
            ..Default::default()
        });
    }
    let origin = origin_of(&first.url)?;
    let here = SafetyPolicy {
        allowed_domains: vec![origin.clone()],
        ..Default::default()
    };
    for (i, did) in recent[..to].iter().enumerate().skip(from - 1) {
        let n = i + 1;
        let after = recent.get(n).map_or(after, |next| &next.before[..]);
        let row = did
            .op
            .pointer("/target/row")
            .and_then(|row| row.as_object());
        let in_row = row.is_some_and(|row| !row.is_empty());
        let expect = result_text(&did.before, after, &given, secrets, in_row);
        let op = did.op["op"].as_str().unwrap_or_default();
        if op == "handoff" && expect.is_none() {
            // The person looked, or approved a step, and changed nothing.
            continue;
        }
        if op != "handoff" && here.check_url(&did.url).is_err() {
            return Err(format!("action {n} is on {}, not on {origin}", did.url));
        }
        if op == "navigate" {
            if let Some(dest) = did.op.get("url").and_then(|u| u.as_str()) {
                if here.check_url(dest).is_err() {
                    return Err(format!("action {n} navigates to {dest}, not on {origin}"));
                }
            }
        }
        if did.secret && origin_of(&did.url).as_ref() != Ok(&origin) {
            return Err(format!(
                "action {n} types a secret on {}, not on {origin}. Save it as a task of its own",
                did.url
            ));
        }
        if op == "click_at" {
            return Err(format!(
                "action {n} clicks at a place, not on a named control"
            ));
        }
        if did.op.get("id").is_some() {
            return Err(format!("the control of action {n} has no name"));
        }
        let mut step: Step = serde_json::from_value(did.op.clone()).map_err(|e| e.to_string())?;
        if step
            .key
            .as_ref()
            .is_some_and(|key| key.chars().count() == 1)
        {
            return Err(format!(
                "action {n} types a single character. Use `fill`, so that the whole value can be a \
                 parameter. For a date field, have a person fill it in after takeover_start, which \
                 is saved as a step for a person"
            ));
        }
        step.url = step.url.map(|url| lift_url(&url, &given));
        step.dialog = step.dialog.map(|text| lift(&text, &given));
        let label = step.target.as_ref().map_or("", |t| &t.label).to_string();
        if let Some(value) = &step.value {
            let known = given.iter().find(|(_, v)| *v == value);
            let name = if did.secret {
                let slug = label.to_lowercase();
                let words = slug.split(|c: char| !c.is_ascii_alphanumeric());
                let words: Vec<&str> = words.filter(|w| !w.is_empty()).collect();
                let mut base = match words.join("_") {
                    slug if slug.is_empty() => format!("secret_{n}"),
                    mut slug => {
                        if slug.len() > 52 {
                            slug.truncate(52);
                            slug = slug.trim_end_matches('_').to_string();
                        }
                        if slug.is_empty() {
                            format!("secret_{n}")
                        } else {
                            slug
                        }
                    }
                };
                // Never collide with or promote a plain parameter from `req.params` to `secret = true`.
                if given.contains_key(&base) {
                    let cand = format!("{base}_secret");
                    base = if given.contains_key(&cand) || params.contains_key(&cand) {
                        format!("{base}_secret_{n}")
                    } else {
                        cand
                    };
                    if base.len() > 64 {
                        base = format!("secret_{n}");
                    }
                }
                base
            } else {
                let name = known.map(|(name, _)| name.clone());
                name.ok_or_else(|| {
                    format!("action {n}: give the value of {label:?} a name in `params`")
                })?
            };
            step.value = Some(format!("{{{{{name}}}}}"));
            params.entry(name).or_default().secret |= did.secret;
        }
        if let Some(target) = &mut step.target {
            let recorded = target.row.clone().unwrap_or_default();
            lift_target(target, &given);
            // The other cells of the row, like a status, can be different next time. But a short
            // value can be in a cell by chance, and then the row has to be all as it was.
            if let Some(row) = &mut target.row {
                let is_name = |(column, cell): (&String, &String)| {
                    let was = recorded.get(column).map_or(0, |was| was.chars().count());
                    cell.contains("{{") && was >= MIN_PART_CHARS
                };
                if row.iter().any(is_name) {
                    row.retain(|_, cell| cell.contains("{{"));
                }
            }
        }
        step.repeatable = req.repeatable.contains(&n);
        step.optional = req.optional.contains(&n);
        step.commit = step.is_commit();
        if step.commit || matches!(op, "click" | "navigate" | "handoff") {
            step.expect = expect.filter(|_| op != "navigate" || !is_handoff(n));
        }
        if step.commit {
            if step.expect.is_none() {
                return Err(format!(
                    "action {n}: nothing new was on the page after {op} {label:?}, so a run could \
                     not tell whether it worked. If it can be done twice without harm, give its \
                     number in `repeatable`"
                ));
            }
            let is_shown =
                |(_, value): &(&String, &String)| did.before.iter().any(|t| says(t, value));
            let shown = given.iter().filter(is_shown);
            step.readback = shown.map(|(name, _)| format!("{{{{{name}}}}}")).collect();
        }
        // Also as a part of a word: better not saved than given away.
        let mut said = json!(step);
        if did.secret {
            said["value"] = Value::Null;
        }
        said["decoded"] = json!(step.url.as_deref().map(decode));
        let said = said.to_string();
        let has = |secret: &String| said.contains(json!(secret).to_string().trim_matches('"'));
        if secrets.iter().any(has) {
            return Err(format!("action {n} has the value of a secret in it"));
        }
        steps.push(step);
        numbers.push(Some(n));
    }
    let used = json!(steps).to_string();
    if let Some(name) = params
        .keys()
        .find(|n| !used.contains(&format!("{{{{{n}}}}}")))
    {
        return Err(format!("no action uses the value of `{name}`"));
    }
    let flow = Flow {
        schema_version: 1,
        name: name.into(),
        origin,
        params,
        steps,
    };
    // Scan the entire serialized Flow (name, origin, params, steps, auto-prepended navigate URL,
    // `+`/percent-encoded query strings, and separator-stripped alphanumeric forms) for any secret.
    let full_flow_json = json!(&flow).to_string();
    let decoded_all = decode(&full_flow_json);
    let decoded_plus = decode(&full_flow_json.replace('+', "%20"));
    let alnum_only =
        |s: &str| -> String { s.chars().filter(|c| c.is_ascii_alphanumeric()).collect() };
    let full_alnum = alnum_only(&decoded_plus);
    for secret in secrets {
        if secret.is_empty() {
            continue;
        }
        let escaped = json!(secret).to_string();
        let needle = escaped.trim_matches('"');
        let secret_alnum = alnum_only(secret);
        let formatted_hit = secret_alnum.len() >= 6 && full_alnum.contains(&secret_alnum);
        if full_flow_json.contains(needle)
            || decoded_all.contains(secret)
            || decoded_plus.contains(secret)
            || formatted_hit
        {
            return Err("the saved flow contains the value of a secret".into());
        }
    }
    check(&flow)?;
    Ok((flow, numbers))
}

/// Whether every step can be read once the parameters are filled in.
fn check(flow: &Flow) -> Result<(), String> {
    if flow.schema_version != 1 {
        return Err(format!("unknown schema_version {}", flow.schema_version));
    }
    let args = flow.params.keys().map(|name| (name.clone(), "x".into()));
    let args: Args = args.collect();
    if let Some(name) = args.keys().find(|name| !is_name(name)) {
        return Err(format!("`{name}` cannot be the name of a parameter"));
    }
    let secret_names: Args = flow
        .params
        .iter()
        .filter(|(_, p)| p.secret)
        .map(|(n, _)| (n.clone(), String::new()))
        .collect();
    for (i, step) in flow.steps.iter().enumerate() {
        // Secret parameters may ONLY be interpolated into `fill.value` so they can never be
        // exfiltrated via `navigate` URLs, `expect`, `readback`, `target`, or `dialog`.
        if !secret_names.is_empty() {
            let mut stripped = json!(step);
            if step.op == "fill" {
                stripped["value"] = Value::Null;
            }
            if names_any(&stripped, &secret_names) {
                return Err(format!(
                    "step {}: secret parameters may only be used in `fill` `value`",
                    i + 1
                ));
            }
        }
        let read = step.filled(&args).and_then(|step| match step.op.as_str() {
            "handoff" if step.expect.is_none() => Err("a handoff needs `expect`".into()),
            "handoff" => Ok(()),
            _ => step.op().map(|_| ()),
        });
        read.map_err(|e| format!("step {}: {e}", i + 1))?;
    }
    (!flow.steps.is_empty())
        .then_some(())
        .ok_or("it has no steps".into())
}

/// What a call needs besides the tab.
struct Place {
    entry: TabEntry,
    encoder: CompactGridEncoder,
    event_tx: broadcast::Sender<TabEvent>,
    flows: PathBuf,
    runs: PathBuf,
    flow_locks: Arc<Mutex<HashMap<String, Arc<Mutex<()>>>>>,
}

impl Place {
    fn file(&self, name: &str) -> PathBuf {
        self.flows.join(format!("{name}.json"))
    }

    fn flow_lock(&self, name: &str) -> Arc<Mutex<()>> {
        let mut map = self.flow_locks.lock().unwrap_or_else(|e| e.into_inner());
        Arc::clone(
            map.entry(name.to_string())
                .or_insert_with(|| Arc::new(Mutex::new(()))),
        )
    }

    fn write(&self, record: &Record) -> Result<(), String> {
        write_whole(
            &record_file(&self.runs, &record.run_id),
            &json!(record).to_string(),
        )
    }

    fn texts(&self, tab: &mut TabSession) -> Result<(RawLayoutFrame, Vec<String>), Stop> {
        let backend = tab
            .backend
            .as_mut()
            .ok_or_else(|| Stop::before("tab backend is not hydrated"))?;
        let raw = backend
            .layout_frame()
            .map_err(|e| Stop::before(e.to_string()))?;
        let texts = page_texts(&tab.extractor.whole_page(&raw));
        Ok((raw, texts))
    }

    /// Whether `text` is on the page more than `old` times by `end`.
    fn sees(&self, tab: &mut TabSession, text: &str, old: usize, end: Instant) -> bool {
        loop {
            let texts = self.texts(tab).map(|(_, texts)| texts).unwrap_or_default();
            if count(&texts, text) > old {
                return true;
            }
            if Instant::now() >= end {
                return false;
            }
            std::thread::sleep(POLL);
        }
    }

    /// Does the next step and waits for its result. Gives back whether its control was there.
    fn do_step(
        &self,
        tab: &mut TabSession,
        run: &mut LastRun,
        approval: Option<&str>,
    ) -> Result<bool, Stop> {
        let n = run.record.next;
        let step = run.current_step().map_err(Stop::before)?.clone();
        let now = step.filled(&run.args()).map_err(Stop::before)?;
        let end = Instant::now() + step.wait();
        if step.op == "handoff" {
            let text = now.expect.as_deref().unwrap_or_default();
            // The person may be signed in still.
            if self.sees(tab, text, 0, Instant::now() + Duration::from_secs(1)) {
                return Ok(true);
            }
            return Err(Stop::before(
                "a person has to do this step. Call takeover_start, give them the URL, and continue \
                 when they are done",
            ));
        }
        let op = now.op().map_err(Stop::before)?;
        let is_secret_step = step.has_any(&run.secrets);
        let commit = step.is_commit() || now.is_commit();
        loop {
            if is_secret_step {
                self.is_own_site(tab, run, &now)?;
            }
            if commit {
                self.ready(tab, run, &now, end)?;
                run.record.commits.push(n);
                run.record.sent = true;
                self.write(&run.record).map_err(Stop::before)?;
                // Looked for after the own record is there, so of two runs at once none goes on.
                if let Err(reason) = none_sent(&self.runs, &run.record) {
                    return Err(Stop::before(reason));
                }
            }
            let ops = std::slice::from_ref(&op);
            let res = TabManager::act_locked_session(
                &self.entry,
                tab,
                &self.encoder,
                &self.event_tx,
                ops,
                approval,
                None,
            );
            let res = res.map_err(|e| Stop {
                sent: true,
                reason: e.to_string(),
                more: Vec::new(),
            })?;
            let Some(halt) = res.halt else { break };
            if commit && !res.sent {
                run.record.commits.pop();
                run.record.sent = false;
                if run.record.commits.is_empty() {
                    let _ = std::fs::remove_file(record_file(&self.runs, &run.record.run_id));
                } else if let Err(write_err) = self.write(&run.record) {
                    return Err(Stop::before(write_err));
                }
            }
            let can_pass = matches!(
                halt,
                BatchHalt::TargetNotUnique { matches: 0, .. }
                    | BatchHalt::TargetNotVisible { .. }
                    | BatchHalt::TargetKeptChanging { .. }
                    | BatchHalt::TargetDisabled { .. }
                    | BatchHalt::OccludedBy { .. }
            );
            if can_pass && Instant::now() < end {
                std::thread::sleep(POLL);
                continue;
            }
            let mut stop = Stop {
                sent: res.sent,
                reason: halt.short_description(),
                more: Vec::new(),
            };
            match halt {
                BatchHalt::TargetNotUnique { matches: 0, .. } if step.optional => return Ok(false),
                BatchHalt::TargetNotUnique { candidates, .. } => {
                    stop.more.push(("candidates", json!(candidates)));
                }
                BatchHalt::ApprovalRequired { pending } => {
                    stop.reason = format!(
                        "needs approval: {}. Call takeover_start and give a person the URL. Once \
                         they have approved it there, continue with this approval_token",
                        pending.action_summary
                    );
                    stop.more.push(("approval_token", json!(pending.token)));
                }
                BatchHalt::Dialog { kind, .. } if kind != "alert" => {
                    stop.reason += ", and was answered with no";
                }
                _ => {}
            }
            return Err(stop);
        }
        if let Some(target) = now
            .target
            .filter(|_| matches!(&*step.op, "fill" | "select" | "check"))
        {
            if let Ok((raw, _)) = self.texts(tab) {
                let field = SetField {
                    held: holds(tab, &raw, &target),
                    page: page_of(&raw.url).into(),
                    typed: now.value.filter(|_| step.op == "fill"),
                    target,
                };
                // Browsers do not say what is in a password field.
                let typed = field.typed.as_ref().filter(|t| !t.is_empty());
                let typed = typed.filter(|_| !step.has_any(&run.secrets));
                if let (Some(typed), Some(held)) = (typed, &field.held) {
                    if !backend_chromium::is_same(held, typed) {
                        let label = &field.target.label;
                        let reason =
                            format!("{label:?} holds {held:?} right after it was filled in");
                        return Err(Stop {
                            sent: true,
                            reason,
                            more: Vec::new(),
                        });
                    }
                }
                if !is_secret_step {
                    run.set.retain(|other| other.target != field.target);
                    run.set.push(field);
                }
            }
        }
        if let Some(text) = &now.expect {
            let old = if commit { count(&run.before, text) } else { 0 };
            if !self.sees(tab, text, old, Instant::now() + step.wait()) {
                let want = step.expect.as_deref().unwrap_or_default();
                return Err(Stop {
                    sent: true,
                    reason: format!("{} was done, but {want:?} is not on the page", step.op),
                    more: Vec::new(),
                });
            }
        }
        if commit {
            run.set.clear();
        }
        Ok(true)
    }

    /// Refuses to type a secret on another site, in a cross-origin frame, or into inline HTML.
    fn is_own_site(&self, tab: &mut TabSession, run: &LastRun, now: &Step) -> Result<(), Stop> {
        if tab.backend.as_ref().is_some_and(|b| b.is_inline_html()) {
            return Err(Stop::before(
                "refusing to type a secret into an inline HTML document",
            ));
        }
        let (raw, _) = self.texts(tab)?;
        if origin_of(&raw.url).as_ref() != Ok(&run.flow.origin) {
            return Err(Stop::before(format!(
                "this step types a secret of {}, and the page is on another site",
                run.flow.origin
            )));
        }
        if let Some(target) = now.target.as_ref() {
            let found = tab.extractor.find_target(&raw, target, false).matches;
            let mut fields = raw.boxes.iter().filter(|b| found.contains(&b.key));
            let is_framed =
                fields.any(|b| b.frame_origin.as_ref().is_some_and(|of| !of.is_empty()));
            if is_framed {
                return Err(Stop::before(format!(
                    "this step types a secret of {}, and the field is on another site",
                    run.flow.origin
                )));
            }
        }
        Ok(())
    }

    /// Whether all is as it has to be right before a `commit`.
    fn ready(
        &self,
        tab: &mut TabSession,
        run: &mut LastRun,
        now: &Step,
        end: Instant,
    ) -> Result<(), Stop> {
        loop {
            let (raw, texts) = self.texts(tab)?;
            // In a table, other rows can say the same. Then it has to be there once more.
            let is_old = |text: &&String| !now.is_in_row() && count(&texts, text) > 0;
            if let Some(text) = now.expect.as_ref().filter(is_old) {
                return Err(Stop::before(format!(
                    "{text:?} is already on the page, so it could not confirm this step"
                )));
            }
            // A field with the same label on another page is another field.
            let here = |field: &&SetField| field.page == page_of(&raw.url);
            for field in run.set.iter().filter(here) {
                let (target, held) = (&field.target, &field.held);
                let holds = holds(tab, &raw, target);
                let is_same = |now: &String| {
                    let typed = field.typed.as_ref();
                    typed.is_some_and(|typed| backend_chromium::is_same(now, typed))
                };
                // A field of a screen before this one cannot be read again.
                if let Some(current_val) = holds
                    .as_ref()
                    .filter(|now| Some(*now) != held.as_ref() && !is_same(now))
                {
                    let mut reason = format!("{:?} holds {:?} now", target.label, current_val);
                    tab.extractor.mask_sensitive_text(&mut reason);
                    return Err(Stop::before(reason));
                }
            }
            let is_shown = |value: &String| texts.iter().any(|t| has_word(t, value));
            let Some(missing) = now.readback.iter().find(|v| !is_shown(v)) else {
                run.before = texts;
                return Ok(());
            };
            if Instant::now() >= end {
                return Err(Stop::before(format!("{missing:?} is not on the page")));
            }
            std::thread::sleep(POLL);
        }
    }

    /// Does the steps that are left. Gives back the reply, and whether all is done.
    fn go(
        &self,
        tab: &mut TabSession,
        run: &mut LastRun,
        mut approval: Option<&str>,
    ) -> Result<(Value, bool), String> {
        let total = run.flow.steps.len();
        while run.record.next <= total {
            let n = run.record.next;
            match self.do_step(tab, run, approval.take()) {
                Ok(was_there) => {
                    if !was_there {
                        run.skipped.push(n);
                    }
                    self.advance(run, was_there)?;
                }
                Err(stop) => return self.stopped(tab, run, stop).map(|reply| (reply, false)),
            }
        }
        let page = self.page(tab);
        let mut reply =
            json!({"done": true, "steps": total, "run_id": run.record.run_id, "page": page});
        if !run.skipped.is_empty() {
            reply["skipped"] = json!(run.skipped);
        }
        let _ = std::fs::remove_file(record_file(&self.runs, &run.record.run_id));
        Ok((reply, true))
    }

    /// Counts the next step as done, and stores it if it was changed.
    fn advance(&self, run: &mut LastRun, worked: bool) -> Result<(), String> {
        let n = run.record.next;
        let old_done_len = run.record.done.len();
        let old_next = run.record.next;
        let old_sent = run.record.sent;
        run.record.done.push(n);
        run.record.next = n + 1;
        run.record.sent = false;
        if !run.record.commits.is_empty() {
            if let Err(e) = self.write(&run.record) {
                run.record.done.truncate(old_done_len);
                run.record.next = old_next;
                run.record.sent = old_sent;
                return Err(e);
            }
        }
        if run.unsaved == Some(n) && worked {
            let flow_lock = self.flow_lock(&run.record.flow);
            let _flow_guard = flow_lock.lock().unwrap_or_else(|e| e.into_inner());
            let text = serde_json::to_string_pretty(&run.flow).map_err(|e| e.to_string())? + "\n";
            if let Err(e) = write_whole(&self.file(&run.record.flow), &text) {
                run.record.done.truncate(old_done_len);
                run.record.next = old_next;
                run.record.sent = old_sent;
                if !run.record.commits.is_empty() {
                    let _ = self.write(&run.record);
                }
                return Err(e);
            }
            run.unsaved = None;
            run.text = text;
        }
        // With a banner put away first, the changed step is still to come.
        if run.unsaved.is_none() {
            run.old_target = None;
        }
        run.happened = None;
        Ok(())
    }

    fn page(&self, tab: &mut TabSession) -> String {
        let page = TabManager::snapshot_locked_session(&self.entry, tab, &self.encoder);
        page.map_or_else(|e| e.to_string(), |page| page.shorthand)
    }

    fn stopped(
        &self,
        tab: &mut TabSession,
        run: &mut LastRun,
        stop: Stop,
    ) -> Result<Value, String> {
        let n = run.record.next;
        run.record.sent = stop.sent;
        if !stop.sent {
            run.record.commits.retain(|&c| c != n);
        }
        if !stop.sent {
            run.before = self.texts(tab).map(|(_, texts)| texts).unwrap_or_default();
        }
        run.document = tab.backend.as_ref().and_then(|b| b.document_id());
        self.write(&run.record)?;
        let state = if stop.sent {
            "sent_unconfirmed"
        } else {
            "not_sent"
        };
        let mut reason = stop.reason;
        tab.extractor.mask_sensitive_text(&mut reason);
        let step_val = run.current_step().ok().map(|s| json!(s));
        let mut reply = json!({
            "stopped_at": n, "of": run.flow.steps.len(), "run_id": run.record.run_id,
            "tab_id": tab.tab_id, "step_state": state, "reason": reason,
            "step": step_val, "done": run.record.done, "page": self.page(tab),
        });
        for (key, mut value) in stop.more {
            mask_json_value(&tab.extractor, &mut value);
            reply[key] = value;
        }
        Ok(reply)
    }
}

fn mask_json_value(extractor: &SemanticExtractor, val: &mut Value) {
    match val {
        Value::String(s) => extractor.mask_sensitive_text(s),
        Value::Array(arr) => {
            for item in arr {
                mask_json_value(extractor, item);
            }
        }
        Value::Object(map) => {
            for item in map.values_mut() {
                mask_json_value(extractor, item);
            }
        }
        _ => {}
    }
}

fn record_file(runs: &Path, run_id: &str) -> PathBuf {
    runs.join(format!("{run_id}.json"))
}

/// What a field holds, if there is exactly one that fits.
fn holds(tab: &TabSession, raw: &RawLayoutFrame, target: &Target) -> Option<String> {
    let found = tab.extractor.find_target(raw, target, false).matches;
    let &[key] = &found[..] else { return None };
    let field = raw.boxes.iter().find(|b| b.key == key)?;
    let checked = field.interactivity.checked.or(field.aria_checked);
    checked.map(|c| c.to_string()).or(field.value.clone())
}

/// Refuses if an unfinished run of the same task has sent something already.
/// Fails closed if the runs directory or any run ledger cannot be read/parsed.
fn none_sent(runs: &Path, own: &Record) -> Result<(), String> {
    let entries = match std::fs::read_dir(runs) {
        Ok(entries) => entries,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(()),
        Err(e) => {
            return Err(format!(
                "cannot verify prior committed runs in {}: {e}",
                runs.display()
            ));
        }
    };
    for entry in entries {
        let file =
            entry.map_err(|e| format!("cannot read directory entry in {}: {e}", runs.display()))?;
        let path = file.path();
        let is_record = path
            .file_name()
            .and_then(|s| s.to_str())
            .is_some_and(|name| !name.starts_with('.') && name.ends_with(".json"));
        if !is_record {
            continue;
        }
        let text = match std::fs::read_to_string(&path) {
            Ok(t) => t,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => continue,
            Err(e) => {
                return Err(format!(
                    "cannot verify prior run record {}: {e}",
                    path.display()
                ));
            }
        };
        let other: Record = serde_json::from_str(&text).map_err(|e| {
            format!(
                "corrupt run record {} blocks commit safety verification ({e}); inspect the site and remove or fix the file before retrying",
                path.display()
            )
        })?;
        let is_same = other.flow == own.flow && other.args == own.args;
        if let (true, Some(step)) = (is_same && other.run_id != own.run_id, other.commits.last()) {
            return Err(format!(
                "run {} with the same args has already sent step {step} and did not finish. If its \
                 tab is open, continue it. Else look at the site, and if all of it has to be done \
                 again, delete {}",
                other.run_id,
                path.display()
            ));
        }
    }
    Ok(())
}

impl Patch {
    /// Changes `step`. Gives back whether the change can be stored: a value of this run gets its
    /// `{{name}}` back, which takes values that can be told apart.
    fn apply(&self, step: &mut Step, args: &Args) -> Result<bool, String> {
        let known = twins(args).is_none();
        let back = |new: &str, old: Option<&str>| {
            let is_old = |old: &&str| fill(old, args, false).is_ok_and(|text| text == new);
            old.filter(is_old)
                .map_or_else(|| lift(new, args), String::from)
        };
        if let Some(changes) = &self.target {
            let old = step.target.clone().ok_or("this step has no target")?;
            let mut fields = json!(old);
            for (field, value) in changes {
                fields[field] = value.clone();
            }
            if let Some(map) = fields.as_object_mut() {
                map.retain(|_, v| !v.is_null());
            }
            let mut new: Target = serde_json::from_value(fields).map_err(|e| e.to_string())?;
            new.label = back(&new.label, Some(&old.label));
            new.under = new.under.map(|text| back(&text, old.under.as_deref()));
            for (column, cell) in new.row.iter_mut().flatten() {
                let old = old.row.as_ref().and_then(|row| row.get(column));
                *cell = back(cell, old.map(String::as_str));
            }
            step.target = Some(new);
        }
        if let Some(text) = &self.expect {
            step.expect = Some(back(text, step.expect.as_deref()));
        }
        step.wait_s = self.wait_s.or(step.wait_s);
        step.commit = step.is_commit();
        if step.commit && step.expect.is_none() {
            return Err("a click like this needs `expect`".into());
        }
        Ok(known)
    }
}

impl TabManager {
    /// Where `run` keeps the saved tasks.
    pub fn set_flows_dir(&mut self, dir: impl Into<PathBuf>) {
        self.flows_dir = dir.into();
    }

    /// Adds to what `run` can save.
    pub(super) fn remember(tab: &mut TabSession, steps: impl IntoIterator<Item = DoneStep>) {
        for mut step in steps {
            if step.secret {
                if let Some(value) = step.op["value"].as_str().filter(|v| !v.is_empty()) {
                    if !tab.typed_secrets.iter().any(|s| s == value) {
                        if tab.typed_secrets.len() >= 256 {
                            tab.typed_secrets.remove(0);
                        }
                        tab.typed_secrets.push(value.into());
                    }
                }
                step.op["value"] = "".into();
            }
            tab.recent.push(step);
        }
        let old = tab.recent.len().saturating_sub(MAX_RECENT);
        tab.recent.drain(..old);
    }

    pub(super) fn remember_page(tab: &mut TabSession, url: &str) {
        let op = json!({"op": "navigate", "url": url});
        let step = DoneStep {
            op,
            secret: false,
            url: url.into(),
            before: Vec::new(),
        };
        Self::remember(tab, [step]);
    }

    /// Notes what the page says when a person takes over, and then what they did as one step.
    pub(super) fn remember_takeover(tab: &mut TabSession, starts: bool) {
        if !starts {
            if let Some(step) = tab.handoff.take() {
                Self::remember(tab, [step]);
            }
            return;
        }
        let Some(Ok(raw)) = tab.backend.as_mut().map(|b| b.layout_frame()) else {
            return;
        };
        // A second link for the same takeover does not start a new one.
        tab.handoff.get_or_insert_with(|| DoneStep {
            op: json!({"op": "handoff"}),
            secret: false,
            url: raw.url.clone(),
            before: page_texts(&tab.extractor.whole_page(&raw)),
        });
    }

    pub fn run_concurrent(
        tabs: &Arc<Mutex<TabManager>>,
        req: RunRequest,
    ) -> Result<Value, DaemonError> {
        let kinds = [&req.save, &req.name, &req.run_id];
        if kinds.iter().filter(|k| k.is_some()).count() != 1 {
            let reason = "give exactly one of `save`, `name` and `run_id`";
            return Err(DaemonError::InvalidArgument(reason.into()));
        }
        for name in kinds.into_iter().flatten() {
            ProfileStore::validate_name(name)
                .map_err(|_| DaemonError::InvalidArgument(format!("bad name `{name}`")))?;
        }
        if let Some(name) = &req.save {
            Self::save_flow(tabs, name, &req)
        } else if let Some(name) = &req.name {
            Self::start_run(tabs, name, &req)
        } else {
            Self::continue_run(tabs, req.run_id.as_deref().unwrap_or_default(), &req)
        }
    }

    fn place(tabs: &Arc<Mutex<TabManager>>, tab_id: &str) -> Result<Place, DaemonError> {
        let mgr = tabs.lock().unwrap_or_else(|e| e.into_inner());
        let entry = mgr.tabs.get(tab_id).cloned();
        Ok(Place {
            entry: entry.ok_or_else(|| DaemonError::TabNotFound(tab_id.into()))?,
            encoder: mgr.encoder.clone(),
            event_tx: mgr.event_tx.clone(),
            flows: mgr.flows_dir.clone(),
            runs: mgr.runs_dir(),
            flow_locks: Arc::clone(&mgr.flow_locks),
        })
    }

    pub(super) fn runs_dir(&self) -> PathBuf {
        self.profile_store.root_dir().join("runs")
    }

    fn save_flow(
        tabs: &Arc<Mutex<TabManager>>,
        name: &str,
        req: &RunRequest,
    ) -> Result<Value, DaemonError> {
        let tab_id = req.tab_id.as_deref();
        let tab_id = tab_id.ok_or(DaemonError::InvalidArgument("missing `tab_id`".into()))?;
        let place = Self::place(tabs, tab_id)?;
        let mut tab = Self::lock_hydrated_session(tabs, &place.entry, false)?;
        let raw = Self::backend_mut(&mut tab)?.layout_frame()?;
        let after = page_texts(&tab.extractor.whole_page(&raw));
        let made = make_flow(name, &tab.recent, &after, req, &tab.typed_secrets);
        let (flow, numbers) = made.map_err(DaemonError::Refused)?;
        let file = place.file(name);
        let text = serde_json::to_string_pretty(&flow)
            .map_err(|e| DaemonError::Refused(format!("failed to serialize flow: {e}")))?
            + "\n";
        let flow_lock = place.flow_lock(name);
        let _flow_guard = flow_lock.lock().unwrap_or_else(|e| e.into_inner());
        write_whole(&file, &text).map_err(DaemonError::Refused)?;
        let mut reply = json!(flow);
        reply["file"] = json!(file);
        let steps = reply["steps"].as_array_mut().into_iter().flatten();
        for (step, number) in steps.zip(numbers) {
            step["action"] = json!(number);
        }
        Ok(reply)
    }

    fn start_run(
        tabs: &Arc<Mutex<TabManager>>,
        name: &str,
        req: &RunRequest,
    ) -> Result<Value, DaemonError> {
        let refuse = |reason: String| DaemonError::Refused(reason);
        let (file, runs) = {
            let mgr = tabs.lock().unwrap_or_else(|e| e.into_inner());
            (mgr.flows_dir.join(format!("{name}.json")), mgr.runs_dir())
        };
        let broken = |e: String| refuse(format!("{}: {e}", file.display()));
        let text = std::fs::read_to_string(&file).map_err(|e| broken(e.to_string()))?;
        let flow: Flow = serde_json::from_str(&text).map_err(|e| broken(e.to_string()))?;
        check(&flow).map_err(broken)?;

        let args = texts_of(&req.args).map_err(refuse)?;
        let mut secrets = Args::new();
        for (name, param) in &flow.params {
            if param.secret {
                let var = secret_var(&flow.origin, name).map_err(refuse)?;
                let value = std::env::var(&var);
                let value = value.map_err(|_| refuse(format!("set {var} in the environment")))?;
                secrets.insert(name.clone(), value);
            } else if !args.contains_key(name) {
                return Err(refuse(format!("missing `{name}` in `args`")));
            }
        }
        let is_plain = |name: &&String| flow.params.get(*name).is_some_and(|p| !p.secret);
        if let Some(name) = args.keys().find(|name| !is_plain(name)) {
            return Err(refuse(format!(
                "`{name}` is no parameter that `args` can set"
            )));
        }
        let record = Record {
            run_id: format!("r_{}", Uuid::new_v4().simple()),
            flow: name.into(),
            args,
            next: 1,
            done: Vec::new(),
            commits: Vec::new(),
            sent: false,
        };
        none_sent(&runs, &record).map_err(refuse)?;

        let tab_id = match &req.tab_id {
            Some(tab_id) => tab_id.clone(),
            None => Self::open_tab_concurrent(tabs, None, None, None, None, false)?.tab_id,
        };
        let place = Self::place(tabs, &tab_id)?;
        // shortcut: other processes are only seen by what they have sent, lock a file in `runs` if
        // several are to share a data directory
        let (twin, displaced) = {
            let mut mgr = tabs.lock().unwrap_or_else(|e| e.into_inner());
            let TabManager { runs, tabs, .. } = &mut *mgr;
            // Include same-tab unfinished runs so two concurrent `start_run` calls targeting the
            // same `tab_id` cannot bypass the twin check and double-execute commits (C4).
            let is_twin = |run: &&OpenRun| {
                let is_same = run.flow == record.flow && run.args == record.args;
                is_same && tabs.contains_key(&run.tab_id)
            };
            let twin = runs.values().find(is_twin).map(|run| run.tab_id.clone());
            let mut displaced: Vec<(String, OpenRun)> = Vec::new();
            if twin.is_none() {
                // Refuse starting a second run on a tab whose run is already in-flight (or whose
                // session lock is actively held).
                let tab_busy = runs.values().any(|r| r.tab_id == tab_id && r.in_flight)
                    || (runs.values().any(|r| r.tab_id == tab_id)
                        && place.entry.session.try_lock().is_err());
                if tab_busy {
                    return Err(refuse(format!(
                        "tab {tab_id} is busy running another task; wait for it to finish or open a new tab"
                    )));
                }
                // Temporarily displace any stopped run on this tab; restore if hydration fails.
                let old_ids: Vec<String> = runs
                    .iter()
                    .filter(|(_, run)| run.tab_id == tab_id)
                    .map(|(id, _)| id.clone())
                    .collect();
                for id in old_ids {
                    if let Some(old_run) = runs.remove(&id) {
                        displaced.push((id, old_run));
                    }
                }
                let open = OpenRun {
                    tab_id: tab_id.clone(),
                    flow: record.flow.clone(),
                    args: record.args.clone(),
                    in_flight: true,
                };
                runs.insert(record.run_id.clone(), open);
            }
            (twin, displaced)
        };
        if let Some(twin) = twin {
            if req.tab_id.is_none() {
                Self::close_tab_concurrent(tabs, &tab_id)?;
            }
            return Err(refuse(format!(
                "a run with the same args is not finished in tab {twin}. Continue it, or close that \
                 tab"
            )));
        }
        let mut tab = match Self::lock_hydrated_session(tabs, &place.entry, false) {
            Ok(tab) => {
                for (old_id, _) in displaced {
                    remove_uncommitted_run_record(&runs, &old_id);
                }
                tab
            }
            Err(err) => {
                {
                    let mut mgr = tabs.lock().unwrap_or_else(|e| e.into_inner());
                    mgr.runs.remove(&record.run_id);
                    for (old_id, old_run) in displaced {
                        mgr.runs.insert(old_id, old_run);
                    }
                }
                if req.tab_id.is_none() {
                    let _ = Self::close_tab_concurrent(tabs, &tab_id);
                }
                return Err(err);
            }
        };
        for (name, value) in &secrets {
            let mask = (name.clone(), value.clone());
            if !tab.extractor.field_masks.contains(&mask) {
                if tab.extractor.field_masks.len() >= 256 {
                    tab.extractor.field_masks.remove(0);
                }
                tab.extractor.field_masks.push(mask.clone());
            }
            if value.chars().count() >= MIN_MASK_CHARS && !tab.extractor.masks.contains(&mask) {
                if tab.extractor.masks.len() >= 256 {
                    tab.extractor.masks.remove(0);
                }
                tab.extractor.masks.push(mask);
            }
        }
        for val in secrets.values().filter(|v| !v.is_empty()) {
            if !tab.typed_secrets.contains(val) {
                if tab.typed_secrets.len() >= 256 {
                    tab.typed_secrets.remove(0);
                }
                tab.typed_secrets.push(val.clone());
            }
        }
        let run = LastRun {
            record,
            flow,
            text,
            secrets,
            own_tab: req.tab_id.is_none(),
            document: None,
            before: Vec::new(),
            set: Vec::new(),
            skipped: Vec::new(),
            unsaved: None,
            old_target: None,
            happened: None,
        };
        Self::drive(tabs, &place, tab, run, |place, tab, run| {
            place.go(tab, run, req.approval_token.as_deref())
        })
    }

    /// Runs `work` with the tab kept on the site of the flow, and closes the tab when all is done.
    fn drive(
        tabs: &Arc<Mutex<TabManager>>,
        place: &Place,
        mut tab: std::sync::MutexGuard<'_, TabSession>,
        mut run: LastRun,
        work: impl FnOnce(&Place, &mut TabSession, &mut LastRun) -> Result<(Value, bool), String>,
    ) -> Result<Value, DaemonError> {
        let run_id_for_guard = run.record.run_id.clone();
        struct InFlightResetGuard {
            tabs: Arc<Mutex<TabManager>>,
            run_id: String,
        }
        impl Drop for InFlightResetGuard {
            fn drop(&mut self) {
                let mut mgr = self.tabs.lock().unwrap_or_else(|e| e.into_inner());
                if let Some(open) = mgr.runs.get_mut(&self.run_id) {
                    open.in_flight = false;
                }
            }
        }
        let _in_flight_guard = InFlightResetGuard {
            tabs: Arc::clone(tabs),
            run_id: run_id_for_guard,
        };

        let allowed = tab.policy.check_url(&run.flow.origin);
        let before = tab.policy.allowed_domains.clone();
        struct PolicyRestoreGuard<'a, 'b> {
            tab: &'a mut std::sync::MutexGuard<'b, TabSession>,
            before: Vec<String>,
        }
        impl Drop for PolicyRestoreGuard<'_, '_> {
            fn drop(&mut self) {
                self.tab.policy.allowed_domains = std::mem::take(&mut self.before);
                TabManager::sync_backend_url_guard(self.tab);
            }
        }
        let result = {
            let guard = PolicyRestoreGuard {
                tab: &mut tab,
                before,
            };
            allowed.and_then(|()| {
                guard.tab.policy.allowed_domains = vec![run.flow.origin.clone()];
                Self::sync_backend_url_guard(guard.tab);
                work(place, guard.tab, &mut run)
            })
        };
        tab.last_active_ms = now_ms();
        let done = matches!(result, Ok((_, true)));
        let failed_before_start = result.is_err() && run.record.done.is_empty() && !run.record.sent;
        let (run_id, own_tab) = (run.record.run_id.clone(), run.own_tab);
        let tab_id = tab.tab_id.clone();
        tab.last_run = (!done && !failed_before_start).then_some(run);
        drop(tab);
        if done || failed_before_start {
            let mut mgr = tabs.lock().unwrap_or_else(|e| e.into_inner());
            mgr.runs.remove(&run_id);
            drop(mgr);
            if own_tab {
                let _ = Self::close_tab_concurrent(tabs, &tab_id);
            }
        }
        result.map(|(reply, _)| reply).map_err(DaemonError::Refused)
    }

    fn continue_run(
        tabs: &Arc<Mutex<TabManager>>,
        run_id: &str,
        req: &RunRequest,
    ) -> Result<Value, DaemonError> {
        let (tab_id, runs) = {
            let mut mgr = tabs.lock().unwrap_or_else(|e| e.into_inner());
            let runs_dir = mgr.runs_dir();
            if let Some(open) = mgr.runs.get_mut(run_id) {
                if open.in_flight {
                    return Err(DaemonError::Refused(format!(
                        "run {run_id} is already running; wait for it to finish"
                    )));
                }
                open.in_flight = true;
                (Some(open.tab_id.clone()), runs_dir)
            } else {
                (None, runs_dir)
            }
        };
        struct ResetContinueInFlight {
            tabs: Arc<Mutex<TabManager>>,
            run_id: String,
            armed: bool,
        }
        impl Drop for ResetContinueInFlight {
            fn drop(&mut self) {
                if self.armed {
                    let mut mgr = self.tabs.lock().unwrap_or_else(|e| e.into_inner());
                    if let Some(open) = mgr.runs.get_mut(&self.run_id) {
                        open.in_flight = false;
                    }
                }
            }
        }
        let mut continue_guard = ResetContinueInFlight {
            tabs: Arc::clone(tabs),
            run_id: run_id.to_string(),
            armed: tab_id.is_some(),
        };
        let place = tab_id.and_then(|tab_id| Self::place(tabs, &tab_id).ok());
        let Some(place) = place else {
            return Err(DaemonError::Refused(tab_lost(&runs, run_id)));
        };
        let mut tab = place
            .entry
            .session
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        let is_there = tab
            .backend
            .as_mut()
            .is_some_and(|b| b.layout_frame().is_ok());
        if !is_there {
            let had_matching_run = tab
                .last_run
                .as_ref()
                .is_some_and(|run| run.record.run_id == run_id);
            let is_hibernated = tab.backend.is_none();
            if !had_matching_run || is_hibernated {
                tab.last_run.take_if(|run| run.record.run_id == run_id);
                drop(tab);
                let mut mgr = tabs.lock().unwrap_or_else(|e| e.into_inner());
                mgr.runs.remove(run_id);
                continue_guard.armed = false;
                return Err(DaemonError::Refused(tab_lost(&runs, run_id)));
            }
            return Err(DaemonError::Refused(
                "tab backend temporarily unavailable; retry continue once the tab settles".into(),
            ));
        }
        let is_it = |run: &mut LastRun| run.record.run_id == run_id;
        let Some(run) = tab.last_run.take_if(is_it) else {
            drop(tab);
            let mut mgr = tabs.lock().unwrap_or_else(|e| e.into_inner());
            mgr.runs.remove(run_id);
            continue_guard.armed = false;
            return Err(DaemonError::Refused(tab_lost(&runs, run_id)));
        };
        continue_guard.armed = false;
        Self::drive(tabs, &place, tab, run, |place, tab, run| {
            place.resume(tab, run, req)
        })
    }

    /// Extracts idle run-owned tabs from `self.tabs` so callers can drop slow browser
    /// backends outside `Mutex<TabManager>` (and off Tokio async worker threads).
    pub(crate) fn take_idle_run_entries(&mut self, now: u64) -> Vec<TabEntry> {
        let is_idle = |entry: &TabEntry| {
            entry.session.try_lock().is_ok_and(|tab| {
                tab.last_run.as_ref().is_some_and(|run| run.own_tab)
                    && tab.takeover_token.is_none()
                    && now.saturating_sub(tab.last_active_ms) >= IDLE_RUN_MS
            })
        };
        let idle: Vec<String> = self
            .tabs
            .iter()
            .filter(|(_, entry)| is_idle(entry))
            .map(|(id, _)| id.clone())
            .collect();
        let mut removed = Vec::with_capacity(idle.len());
        let mut removed_runs = Vec::new();
        for tab_id in idle {
            if let Some(entry) = self.tabs.remove(&tab_id) {
                entry.closed.store(true, Ordering::SeqCst);
                removed_runs.extend(self.remove_runs_for_tab(&tab_id));
                self.shared
                    .takeover_tokens
                    .write()
                    .unwrap_or_else(|e| e.into_inner())
                    .retain(|_, v| v.tab_id != tab_id);
                removed.push(entry);
            }
        }
        let runs_dir = self.runs_dir();
        for run_id in removed_runs {
            remove_uncommitted_run_record(&runs_dir, &run_id);
        }
        let active_run_ids: std::collections::HashSet<String> = self.runs.keys().cloned().collect();
        prune_stale_uncommitted_run_records(
            &runs_dir,
            &active_run_ids,
            Duration::from_millis(IDLE_RUN_MS),
        );
        if !removed.is_empty() {
            self.sync_counters();
        }
        removed
    }

    /// Closes the tabs of runs that nobody has continued for 15 minutes.
    pub fn close_idle_runs(&mut self, now: u64) {
        drop(self.take_idle_run_entries(now));
    }

    /// The answer of a person to whether a sent step has happened.
    pub fn answer_run_concurrent(
        tabs: &Arc<Mutex<TabManager>>,
        takeover_token: &str,
        happened: bool,
    ) -> Result<(), DaemonError> {
        Self::answer_run_checked_concurrent(tabs, takeover_token, happened, None, None)
    }

    /// The answer of a person to whether a specific `(run_id, step)` has happened.
    pub fn answer_run_checked_concurrent(
        tabs: &Arc<Mutex<TabManager>>,
        takeover_token: &str,
        happened: bool,
        expected_run_id: Option<&str>,
        expected_step: Option<usize>,
    ) -> Result<(), DaemonError> {
        let tab_id = {
            let mgr = tabs.lock().unwrap_or_else(|e| e.into_inner());
            mgr.shared.tab_id_for_takeover_token(takeover_token)?
        };
        let place = Self::place(tabs, &tab_id)?;
        let mut tab = place
            .entry
            .session
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        let run = tab.last_run.as_mut().filter(|run| run.question().is_some());
        let run = run.ok_or(DaemonError::Refused("no step waits for an answer".into()))?;
        if let Some(exp_id) = expected_run_id {
            if run.record.run_id != exp_id {
                return Err(DaemonError::Refused(
                    "stale takeover page (different run); reload to confirm the current step"
                        .into(),
                ));
            }
        }
        if let Some(exp_step) = expected_step {
            if run.record.next != exp_step {
                return Err(DaemonError::Refused(
                    "stale takeover page (different step); reload to confirm the current step"
                        .into(),
                ));
            }
        }
        run.happened = Some(happened);
        Ok(())
    }
}

fn tab_lost(runs: &Path, run_id: &str) -> String {
    let file = record_file(runs, run_id);
    let text = std::fs::read_to_string(&file).unwrap_or_default();
    let Ok(record) = serde_json::from_str::<Record>(&text) else {
        return format!("there is no unfinished run {run_id}");
    };
    let done = record.done;
    match record.commits.last() {
        None => {
            let _ = std::fs::remove_file(&file);
            format!(
                "tab_lost: steps {done:?} were done and nothing was sent, so it can start again"
            )
        }
        Some(step) => format!(
            "tab_lost: steps {done:?} were done and step {step} was sent, so it cannot start again \
             from step 1. Look at the site. If all of it has to be done again, delete {}",
            file.display()
        ),
    }
}

impl Place {
    fn resume(
        &self,
        tab: &mut TabSession,
        run: &mut LastRun,
        req: &RunRequest,
    ) -> Result<(Value, bool), String> {
        let at = run.record.next;
        let from = req.from.unwrap_or(at);
        if from != at && from != at + 1 {
            return Err(format!("this run stopped at step {at}"));
        }
        let file = self.file(&run.record.flow);
        if std::fs::read_to_string(&file).ok().as_ref() != Some(&run.text) {
            return Err("the flow file changed since this run stopped".into());
        }
        let args = run.args();
        let asked = json!([
            req.patch.as_ref().map(|p| (&p.target, &p.expect)),
            req.dismiss
        ]);
        let moves = req
            .patch
            .as_ref()
            .is_some_and(|patch| patch.target.is_some());
        if names_any(&asked, &run.secrets) || moves && run.current_step()?.has_any(&run.secrets) {
            return Err(
                "a secret stays in its field. If the field has another name now, a person has to \
                 change the target of this step in the flow file"
                    .into(),
            );
        }
        // A change that does not lead to a result must not stay.
        let old = (run.flow.clone(), run.unsaved);
        if let Some(patch) = &req.patch {
            let mut step = run.current_step()?.clone();
            let known = patch.apply(&mut step, &run.record.args)?;
            step.filled(&args).and_then(|step| step.op())?;
            if run.old_target.is_none() {
                run.old_target = run.current_step()?.target.clone();
            }
            run.flow.steps[at - 1] = step;
            run.unsaved = known.then_some(at);
        }
        let refuse = |run: &mut LastRun, reason: String| {
            (run.flow, run.unsaved) = old.clone();
            Err(reason)
        };
        let step = run.current_step()?.clone();
        let expect = match step.filled(&args) {
            Ok(filled) => filled.expect,
            Err(err) => return refuse(run, err),
        };
        let had = expect.as_ref().map_or(0, |text| count(&run.before, text));
        let old_count = if step.is_commit() || !run.record.sent {
            had
        } else {
            0
        };
        let sees = |tab: &mut TabSession| {
            let end = Instant::now() + step.wait();
            expect
                .as_ref()
                .is_some_and(|text| self.sees(tab, text, old_count, end))
        };
        if from == at + 1 && !run.record.sent {
            // Done by hand in the meantime.
            if !sees(tab) {
                let reason =
                    format!("step {at} has not happened: its result is not new on the page");
                return refuse(run, reason);
            }
            // That shows that the result is right, but not that the control is.
            if let Some(target) = run.old_target.take() {
                run.flow.steps[at - 1].target = Some(target);
            }
            if step.is_commit() {
                run.record.commits.push(at);
                run.set.clear();
            }
            self.advance(run, true)?;
        } else if run.record.sent {
            if step.is_commit() && !step.is_in_row() && had > 0 {
                let reason = "that text was on the page before the step, so it proves nothing";
                return refuse(run, reason.into());
            }
            if run.happened == Some(true) || sees(tab) {
                // Step was already sent before any new patch.target could be exercised; never persist
                // an untested target patch into the saved flow.
                if let Some(target) = run.old_target.take() {
                    run.flow.steps[at - 1].target = Some(target);
                }
                self.advance(run, true)?;
                if step.is_commit() {
                    run.set.clear();
                }
            } else if from == at + 1 {
                let reason = format!("step {at} has not happened: its result is not on the page");
                return refuse(run, reason);
            } else if step.is_commit() && run.happened.is_none() {
                let reason = format!(
                    "step {at} was sent and its result is not on the page. It will not be sent \
                     again. Wait and continue, or call takeover_start: a person can say there \
                     whether it has happened"
                );
                return refuse(run, reason);
            }
            run.happened = None;
            run.record
                .commits
                .retain(|&c| c != at || run.record.next > at);
        } else {
            let document = tab.backend.as_ref().and_then(|b| b.document_id());
            let can_move = matches!(&*step.op, "navigate" | "handoff");
            if document != run.document && !can_move {
                let reason = "the page was loaded again since the run stopped, so what was filled \
                              in can be gone. Start the task again";
                return refuse(run, reason.into());
            }
            if let Some(target) = &req.dismiss {
                let mut target = target.clone();
                lift_target(&mut target, &run.record.args);
                let dismiss = Step {
                    op: "click".into(),
                    target: Some(target),
                    repeatable: true,
                    optional: true,
                    ..Default::default()
                };
                run.flow.steps.insert(at - 1, dismiss);
                // Both are stored once the changed step has worked.
                run.unsaved = Some(run.unsaved.map_or(at, |n| n + 1));
            }
        }
        self.go(tab, run, req.approval_token.as_deref())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn did(op: Value, before: &[&str]) -> DoneStep {
        DoneStep {
            op,
            secret: false,
            url: "https://shop.example/bills".into(),
            before: before.iter().map(|t| t.to_string()).collect(),
        }
    }

    fn made(
        steps: &[DoneStep],
        after: &str,
        params: Value,
    ) -> Result<(Value, Vec<Option<usize>>), String> {
        let req = serde_json::from_value(json!({ "params": params })).unwrap();
        let (flow, numbers) = make_flow("x", steps, &[after.to_string()], &req, &["4417".into()])?;
        Ok((json!(flow.steps), numbers))
    }

    fn button(label: &str, row: Value) -> Value {
        json!({"op": "click", "target": {"role": "button", "label": label, "row": row}})
    }

    fn field(label: &str, value: &str) -> Value {
        json!({"op": "fill", "target": {"role": "input", "label": label}, "value": value})
    }

    #[test]
    fn a_short_value_that_is_there_by_chance_names_nothing() {
        let steps = [
            did(field("Quantity", "2"), &["Step 2 of 3"]),
            did(
                button("Order", json!({"Item": "Widget", "Stock": "2"})),
                &["Step 2 of 3", "Widget"],
            ),
        ];
        let (flow, numbers) = made(&steps, "Thank you", json!({"quantity": "2"})).unwrap();
        assert_eq!(flow[2]["target"]["row"]["Item"], "Widget");
        assert_eq!(flow[2].get("readback"), None);
        // The step that opens the page is no action of the tab.
        assert_eq!(numbers, [None, Some(1), Some(2)]);
    }

    #[test]
    fn a_page_that_can_ask_to_sign_in_is_not_expected_to() {
        let steps = [
            did(
                json!({"op": "navigate", "url": "https://shop.example/bills"}),
                &[],
            ),
            did(json!({"op": "handoff"}), &["Sign in"]),
        ];
        let (flow, _) = made(&steps, "Bills", json!({})).unwrap();
        assert_eq!(
            (flow[0].get("expect"), &flow[1]["expect"]),
            (None, &json!("Bills"))
        );
    }

    #[test]
    fn a_secret_that_the_page_repeats_is_not_saved() {
        let steps = [did(button("Go", Value::Null), &["Start"])];
        assert!(made(&steps, "PIN 4417 accepted", json!({}))
            .unwrap_err()
            .contains("nothing new"));
        let mut there = did(
            json!({"op": "navigate", "url": "https://shop.example/a/4417"}),
            &[],
        );
        there.url = "https://shop.example/a/4417".into();
        assert!(made(&[there], "Hi", json!({}))
            .unwrap_err()
            .contains("secret"));
        let mut pin = did(field("密码", ""), &["Start"]);
        pin.secret = true;
        assert_eq!(
            made(&[pin.clone()], "Hi", json!({})).unwrap().0[1]["value"],
            "{{secret_1}}"
        );
        pin.url = "https://login.shop.example/".into();
        let all = [did(field("Name", "Ana"), &["Start"]), pin];
        assert!(made(&all, "Hi", json!({"name": "Ana"}))
            .unwrap_err()
            .contains("action 2"));
    }

    #[test]
    fn a_status_counts_once_more_only_for_a_step_in_a_row() {
        let texts = |all: &[&str]| all.iter().map(|t| t.to_string()).collect::<Vec<_>>();
        let (before, after) = (
            texts(&["Credited", "Open"]),
            texts(&["Credited", "Credited"]),
        );
        let found = |in_row| result_text(&before, &after, &Args::new(), &[], in_row);
        assert_eq!((found(true), found(false)), (Some("Credited".into()), None));
    }

    #[test]
    fn space_can_press_a_button_without_naming_it() {
        let steps = [did(json!({"op": "key_press", "key": "Space"}), &["Start"])];
        assert!(made(&steps, "Start", json!({}))
            .unwrap_err()
            .contains("nothing new"));
        assert_eq!(
            made(&steps, "Sent", json!({})).unwrap().0[1]["commit"],
            true
        );
    }

    #[test]
    fn values_are_whole_words_and_stay_in_their_part_of_an_address() {
        assert!(has_word("Bill $B-1.", "B-1") && has_word("é B-1", "B-1"));
        for other in ["B-10", "A.B-1", "B-1-2", "xB-1"] {
            assert!(!has_word(other, "B-1"), "{other}");
        }
        let args: Args = [("id".to_string(), "a b".to_string())].into();
        let url = "https://x.example/a%20b/a%20b?q=a+b&a%20b=1#a%20b";
        let lifted = "https://x.example/a%20b/{{id}}?q={{id}}&a%20b=1#a%20b";
        assert_eq!(lift_url(url, &args), lifted);
        let evil: Args = [("id".to_string(), "../x?y".to_string())].into();
        assert_eq!(fill("/{{id}}", &evil, true).unwrap(), "/..%2Fx%3Fy");
        assert!(encode("..").is_err());
    }

    #[test]
    fn wave2_secret_isolation_param_collisions_long_labels_commits_and_none_sent_dotfiles() {
        // 1. Secret param collision with plain param MUST disambiguate instead of promoting plain param.
        let mut pin = did(field("PIN", ""), &["Start"]);
        pin.secret = true;
        let steps = [did(field("Memo", "hello"), &["Start"]), pin];
        let req: RunRequest =
            serde_json::from_value(json!({ "params": { "pin": "hello" } })).unwrap();
        let (flow, _) = make_flow("t", &steps, &["Done".into()], &req, &["9999".into()]).unwrap();
        assert!(
            !flow.params["pin"].secret,
            "plain param must stay non-secret"
        );
        assert!(
            flow.params["pin_secret"].secret,
            "colliding secret param must be disambiguated"
        );

        // 2. >64-char secret label truncates cleanly and passes `check(&flow)`.
        let long_label =
            "Please enter your super secret authentication confirmation passcode number right here";
        let mut long_pin = did(field(long_label, ""), &["Start"]);
        long_pin.secret = true;
        let req2: RunRequest = serde_json::from_value(json!({ "params": {} })).unwrap();
        let (flow2, _) =
            make_flow("t2", &[long_pin], &["Done".into()], &req2, &["9999".into()]).unwrap();
        assert!(flow2.params.keys().all(|k| k.len() <= 64));

        // 3. Secret parameter outside `fill.value` (e.g. navigate URL) MUST be rejected by `check`.
        let mut bad_flow = flow.clone();
        bad_flow.steps[0].url = Some("https://shop.example/?leak={{pin_secret}}".into());
        assert!(check(&bad_flow)
            .unwrap_err()
            .contains("secret parameters may only be used in `fill` `value`"));

        // 4. `+`-encoded secret in query URL MUST be rejected by `make_flow`.
        let mut qnav = did(
            json!({"op": "navigate", "url": "https://shop.example/?q=my+secret+pin"}),
            &[],
        );
        qnav.url = "https://shop.example/?q=my+secret+pin".into();
        let req3: RunRequest = serde_json::from_value(json!({ "params": {} })).unwrap();
        assert!(make_flow(
            "t3",
            &[qnav],
            &["Done".into()],
            &req3,
            &["my secret pin".into()],
        )
        .unwrap_err()
        .contains("secret"));

        // 5. MenuItem, risky Link, and literal " " space are commits.
        let menu_step = Step {
            op: "click".into(),
            target: Some(Target {
                role: TargetRole::MenuItem,
                label: "Approve".into(),
                row: None,
                under: None,
            }),
            ..Default::default()
        };
        assert!(menu_step.is_commit());
        let risky_link = Step {
            op: "click".into(),
            target: Some(Target {
                role: TargetRole::Link,
                label: "Confirm Payment".into(),
                row: None,
                under: None,
            }),
            ..Default::default()
        };
        assert!(risky_link.is_commit());
        let space_step = Step {
            op: "key_press".into(),
            key: Some(" ".into()),
            ..Default::default()
        };
        assert!(space_step.is_commit());

        // 6. `secret_var` rejects hostnames containing `_`.
        assert!(secret_var("https://bad_host.example", "pin").is_err());

        // 7. `none_sent` ignores crash-leftover dotfiles (`.r_old.json.tmp`).
        let tmp = tempfile::tempdir().unwrap();
        let rec = Record {
            run_id: "r_old".into(),
            flow: "pay".into(),
            args: Args::new(),
            next: 2,
            done: vec![1],
            commits: vec![2],
            sent: true,
        };
        std::fs::write(
            tmp.path().join(".r_old.json.123.tmp"),
            json!(rec).to_string(),
        )
        .unwrap();
        let own = Record {
            run_id: "r_new".into(),
            ..rec
        };
        assert!(none_sent(tmp.path(), &own).is_ok());
    }
}
