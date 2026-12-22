//! rustyclaude-daemon: keeps a machine's Claude Code sessions running in tmux and
//! exposes them to the RustyClaude app.
//!
//! - Sessions are listed in `~/.config/rustyclaude/daemon.toml` (editable from the app).
//!   Each runs as a normal tmux session with the same name (`tmux attach -t 21wild`),
//!   is started at boot, restarted if it exits, and runs with `--remote-control`.
//! - Each managed session gets its own Claude config dir (`~/.claude-sessions/<name>`),
//!   so its login persists and `/login` in one session never affects another. Shared
//!   settings (settings.json, CLAUDE.md, agents, ...) are symlinked from `~/.claude`.
//! - tmux sessions started by hand are listed too and can be adopted or moved.
//! - Logging in / moving accounts is done by driving `/login` inside the session.

mod tmux;

use std::{
    collections::{HashMap, HashSet},
    path::{Path, PathBuf},
    sync::{Arc, LazyLock, Mutex},
    time::{Duration, Instant},
};

use anyhow::{bail, Context, Result};
use clap::Parser;
use futures_util::{SinkExt, StreamExt};
use regex::Regex;
use rustyclaude_protocol::{self as proto, ClientMsg, DaemonMsg, SessionInfo, SessionMode};
use serde::{Deserialize, Serialize};
use tokio::{
    net::{TcpListener, TcpStream},
    sync::{broadcast, mpsc},
};
use tokio_tungstenite::tungstenite::Message;

static LIMIT: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"(?i)usage limit|limit reached|limit will reset|out of extra usage|reached your [a-z ]*limit").unwrap()
});
/// Claude Code's footer while it's working on a turn.
static BUSY: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"(?i)esc to interrupt").unwrap());
static OAUTH_URL: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"https://\S*oauth\S*").unwrap());
static LOGIN_METHOD: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"(?i)login method").unwrap());
static NEEDS_LOGIN: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"(?i)login method|please run /login|not logged in|invalid api key|oauth token (has )?expired").unwrap()
});
static LOGIN_OK: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"(?i)login successful").unwrap());
static PASTE_CODE: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"(?i)paste code").unwrap());
static LOGIN_FAILED: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"(?i)oauth error|login failed|invalid (authorization )?code").unwrap());
/// --dangerously-skip-permissions confirmation ("No, exit" is the default!).
static BYPASS: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"(?i)yes, i accept").unwrap());
/// Folder trust question ("No, exit" is the default!). The user chose this folder for
/// the session, so it's trusted.
static TRUST: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"(?i)yes, i trust this folder").unwrap());
/// Confirmation menu shown by /remote-control (option 1 is the default).
/// After /login to another account, newer Claude Code asks what to do with the session
/// ("This session belongs to another account"); its default is "Exit Claude Code".
/// Copying it to the new account keeps the conversation and lets Remote Control connect.
static COPY_TO_ACCOUNT: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"(?i)^\W*copy to .* and continue").unwrap());
/// Its confirmation, "Copy this session to <account>?", defaults to "Go Back".
static COPY_CONFIRM: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"(?i)copy this session to ").unwrap());
static CONTINUE_OPTION: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"(?i)^\W*continue\s*$").unwrap());
/// /remote-control while Remote Control is already on: a menu to disconnect or keep it.
static RC_ON_MENU: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"(?i)disconnect this session").unwrap());
static RC_YES_NO: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"(?i)enable remote control\? \(y/n\)").unwrap());
static RC_ENABLE: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"(?i)enable remote control").unwrap());
/// The selected line of an Ink select menu.
static CURSOR: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"^\s*❯").unwrap());
/// Footer under an Ink select menu.
static MENU_FOOTER: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"(?i)enter to confirm").unwrap());
/// First-run / post-login prompts where Enter takes the sensible default.
static ENTER_PROMPTS: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"(?i)press enter to continue|choose the text style|security notes").unwrap()
});

const LOGIN_TIMEOUT: Duration = Duration::from_secs(300);
const RESTART_BACKOFF: Duration = Duration::from_secs(15);
const TICK: Duration = Duration::from_millis(800);
/// Scrollback scanned each tick. Prompts are recognised by their count going up, so
/// text left on screen from earlier logins never triggers anything.
const HISTORY: u32 = 1500;
/// Linked from ~/.claude into each session's own config dir. Conversation history
/// (`projects`, …) is shared so sessions resume your existing conversations and keep
/// them when moved between accounts.
const SHARED: &[&str] = &[
    "projects",
    "todos",
    "file-history",
    "history.jsonl",
    "settings.json",
    "CLAUDE.md",
    "agents",
    "commands",
    "skills",
    "plugins",
    "output-styles",
    "hooks",
    "keybindings.json",
];

#[derive(Parser)]
struct Args {
    /// Address to listen on: the machine's LAN or Tailscale IP.
    #[arg(long, default_value = "127.0.0.1:7878")]
    bind: String,
    /// Shared secret clients must present.
    #[arg(long, env = "RUSTYCLAUDE_TOKEN")]
    token: String,
    /// Claude Code executable.
    #[arg(long, default_value = "claude")]
    claude: String,
    /// tmux executable.
    #[arg(long, default_value = "tmux")]
    tmux: String,
    /// Session list (default: ~/.config/rustyclaude/daemon.toml).
    #[arg(long)]
    config: Option<PathBuf>,
}

// ---- persisted config ----------------------------------------------------------

#[derive(Debug, Clone, Serialize, Deserialize)]
struct SessionDef {
    name: String,
    dir: String,
    /// App account label of the last successful login.
    #[serde(default)]
    account: Option<String>,
    #[serde(default = "yes")]
    autostart: bool,
    /// Set when stopped from the app; autostart resumes after an explicit start.
    #[serde(default)]
    stopped: bool,
    /// Own config dir (~/.claude-sessions/<name>). False for adopted sessions that
    /// keep using whatever config they were started with.
    #[serde(default = "yes")]
    isolated: bool,
    /// Start with --continue when the folder has a previous conversation.
    #[serde(default = "yes")]
    resume: bool,
    #[serde(default)]
    skip_permissions: bool,
    /// Any other flags for `claude`.
    #[serde(default)]
    extra_args: Vec<String>,
}

fn yes() -> bool {
    true
}

#[derive(Debug, Default, Serialize, Deserialize)]
struct DaemonConfig {
    #[serde(default, rename = "session")]
    sessions: Vec<SessionDef>,
}

// ---- runtime state -------------------------------------------------------------

/// How many times each pattern appears in the scrollback.
#[derive(Clone, Copy, Default)]
struct Counts {
    method: usize,
    prompts: usize,
    ok: usize,
    paste: usize,
    failed: usize,
    limit: usize,
}

impl Counts {
    fn of(screen: &str) -> Self {
        // Count lines, not matches: one prompt line can contain several phrases.
        let n = |re: &Regex| screen.lines().filter(|l| re.is_match(l)).count();
        Counts {
            method: n(&LOGIN_METHOD),
            prompts: n(&ENTER_PROMPTS),
            ok: n(&LOGIN_OK),
            paste: n(&PASTE_CODE),
            failed: n(&LOGIN_FAILED),
            limit: n(&LIMIT),
        }
    }
}

struct Login {
    account: String,
    started: Instant,
    baseline_urls: HashSet<String>,
    /// Counts when the login began; only occurrences beyond these are acted on.
    base: Counts,
    /// Enter presses already sent for method menus / prompts.
    method_enters: usize,
    prompt_enters: usize,
    url_sent: bool,
    code_prompted: bool,
    /// Name to give Remote Control afterwards, read before /login (see rc_name).
    rc_name: String,
    /// The session had stopped at its usage limit, or was interrupted for the move: tell it
    /// to continue once moved.
    resume: bool,
    /// /login typed (or not needed: already at the login screen).
    typed: bool,
    /// Escape sent to stop the turn in progress, so /login runs now instead of being queued.
    interrupted: Option<Instant>,
    /// Remote Control connection before the move: it belongs to the old account.
    old_bridge: Option<String>,
}

#[derive(Default)]
struct Live {
    login: Option<Login>,
    /// App account label of the last login done here, for sessions with no SessionDef to
    /// keep it in (started by hand). Lost if the daemon restarts.
    account: Option<String>,
    limited: bool,
    /// Limit messages at or below this count are old (from before the last login).
    limit_base: usize,
    /// Prompt count when the post-login settling began, and Enters sent since.
    settle_base: usize,
    settle_enters: usize,
    needs_login: bool,
    last_start: Option<Instant>,
    /// After a login: keep accepting first-run prompts until then.
    settle_until: Option<Instant>,
    settle_started: Option<Instant>,
    last_settle_enter: Option<Instant>,
    /// Started without --remote-control (no login yet); enable it once logged in.
    rc_pending: bool,
    /// When the daemon last typed /remote-control (its confirmation menu gets answered).
    rc_requested: Option<Instant>,
    /// Last time a "Yes" menu (skip-permissions warning, folder trust) was answered.
    last_menu_answer: Option<Instant>,
    /// Name for the next /remote-control, when it isn't the tmux session's.
    rc_name: Option<String>,
    /// After a move: send "continue" once Remote Control is back on.
    resume_after_rc: bool,
    resume_at: Option<Instant>,
    /// Remote Control is wanted: /remote-control gets typed once the session is idle, and
    /// typed again if its confirmation menu never shows (the keystrokes were lost).
    rc_want: bool,
    rc_tries: u8,
    rc_since: Option<Instant>,
    /// A Remote Control connection that doesn't count (the old account's).
    rc_old_bridge: Option<String>,
    /// Since when a managed session has had no Remote Control connection, and when the
    /// watchdog last tried to bring one back.
    rc_missing_since: Option<Instant>,
    /// /rename to type once the session is idle.
    rename_to: Option<String>,
    renamed_at: Option<Instant>,
    rc_watchdog_at: Option<Instant>,
}

struct State {
    args: Args,
    host: String,
    home: PathBuf,
    config_path: PathBuf,
    cfg: Mutex<DaemonConfig>,
    live: Mutex<HashMap<String, Live>>,
    /// Latest view, pushed to clients when it changes.
    view: Mutex<Vec<SessionInfo>>,
    notify: broadcast::Sender<DaemonMsg>,
}

impl State {
    fn save(&self) {
        let cfg = self.cfg.lock().unwrap();
        let write = || -> Result<()> {
            std::fs::create_dir_all(self.config_path.parent().unwrap())?;
            let tmp = self.config_path.with_extension("toml.tmp");
            std::fs::write(&tmp, toml::to_string_pretty(&*cfg)?)?;
            std::fs::rename(tmp, &self.config_path)?;
            Ok(())
        };
        if let Err(e) = write() {
            eprintln!("saving {}: {e:#}", self.config_path.display());
        }
    }

    fn def(&self, name: &str) -> Option<SessionDef> {
        self.cfg.lock().unwrap().sessions.iter().find(|d| d.name == name).cloned()
    }

    fn update_def(&self, name: &str, f: impl FnOnce(&mut SessionDef)) -> bool {
        let found = {
            let mut cfg = self.cfg.lock().unwrap();
            cfg.sessions.iter_mut().find(|d| d.name == name).map(f).is_some()
        };
        if found {
            self.save();
        }
        found
    }

    fn status(&self, session: &str, status: &str, message: Option<String>) {
        let _ = self.notify.send(DaemonMsg::LoginStatus {
            session: session.into(),
            status: status.into(),
            message,
        });
    }
}

#[tokio::main]
async fn main() -> Result<()> {
    let args = Args::parse();
    tmux::init(&args.tmux);
    let home = std::env::var_os("HOME").map(PathBuf::from).context("HOME not set")?;
    let config_path = args.config.clone().unwrap_or_else(|| home.join(".config/rustyclaude/daemon.toml"));
    let cfg: DaemonConfig = match std::fs::read_to_string(&config_path) {
        Ok(t) => toml::from_str(&t).with_context(|| format!("parsing {}", config_path.display()))?,
        Err(_) => DaemonConfig::default(),
    };
    tmux::version().context("tmux not found; install it (e.g. apt install tmux)")?;

    let listener = TcpListener::bind(&args.bind).await?;
    eprintln!("rustyclaude-daemon listening on ws://{} ({} sessions configured)", args.bind, cfg.sessions.len());
    let state = Arc::new(State {
        host: gethostname::gethostname().to_string_lossy().into_owned(),
        args,
        home,
        config_path,
        cfg: Mutex::new(cfg),
        live: Mutex::new(HashMap::new()),
        view: Mutex::new(Vec::new()),
        notify: broadcast::channel(256).0,
    });

    let st = state.clone();
    std::thread::spawn(move || loop {
        supervise(&st);
        std::thread::sleep(TICK);
    });

    loop {
        let (stream, peer) = listener.accept().await?;
        let st = state.clone();
        tokio::spawn(async move {
            if let Err(e) = handle(stream, st).await {
                eprintln!("{peer}: {e:#}");
            }
        });
    }
}

// ---- sessions ------------------------------------------------------------------

fn valid_name(name: &str) -> bool {
    !name.is_empty() && name.len() <= 64 && name.chars().all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '_')
}

fn expand(home: &Path, p: &str) -> PathBuf {
    match p.trim() {
        "" | "~" => home.to_path_buf(),
        c if c.starts_with("~/") => home.join(&c[2..]),
        c => PathBuf::from(c),
    }
}

fn session_config_dir(st: &State, def: &SessionDef) -> PathBuf {
    if def.isolated {
        st.home.join(".claude-sessions").join(&def.name)
    } else {
        std::env::var_os("CLAUDE_CONFIG_DIR").map(PathBuf::from).unwrap_or_else(|| st.home.join(".claude"))
    }
}

fn has_credentials(dir: &Path) -> bool {
    dir.join(".credentials.json").exists()
}

/// Creates the per-session config dir and links shared settings from ~/.claude.
fn prepare_config_dir(st: &State, dir: &Path) -> Result<()> {
    std::fs::create_dir_all(dir)?;
    let shared = st.home.join(".claude");
    for item in SHARED {
        let src = shared.join(item);
        let dst = dir.join(item);
        let dst_meta = std::fs::symlink_metadata(&dst).ok();
        if dst_meta.as_ref().is_some_and(|m| m.file_type().is_symlink()) {
            continue;
        }
        // Claude already created a real directory here (e.g. a conversation started
        // before history was shared): move its contents into the shared one first.
        if dst_meta.as_ref().is_some_and(|m| m.is_dir()) {
            std::fs::create_dir_all(&src)?;
            merge_dir(&dst, &src)?;
            std::fs::remove_dir_all(&dst)?;
        } else if dst_meta.is_some() {
            continue; // a real file: leave it alone
        }
        let is_dir_item = !item.contains('.');
        if !src.exists() && is_dir_item {
            std::fs::create_dir_all(&src)?;
        }
        if src.exists() {
            #[cfg(unix)]
            std::os::unix::fs::symlink(&src, &dst).with_context(|| format!("linking {}", dst.display()))?;
        }
    }
    Ok(())
}

fn project_key(dir: &Path) -> String {
    dir.to_string_lossy().chars().map(|c| if c.is_ascii_alphanumeric() { c } else { '-' }).collect()
}

/// Moves everything in `from` into `to`, recursing into directories; never overwrites.
fn merge_dir(from: &Path, to: &Path) -> Result<()> {
    for entry in std::fs::read_dir(from)? {
        let entry = entry?;
        let target = to.join(entry.file_name());
        if entry.file_type()?.is_dir() {
            std::fs::create_dir_all(&target)?;
            merge_dir(&entry.path(), &target)?;
        } else if !target.exists() {
            std::fs::rename(entry.path(), &target).or_else(|_| std::fs::copy(entry.path(), &target).map(|_| ()))?;
        }
    }
    Ok(())
}

/// Claude Code stores a folder's conversations in projects/<path with non-alphanumerics as '-'>.
fn has_conversation(cfg_dir: &Path, dir: &Path) -> bool {
    std::fs::read_dir(cfg_dir.join("projects").join(project_key(dir)))
        .map(|rd| rd.flatten().any(|e| e.path().extension().is_some_and(|x| x == "jsonl")))
        .unwrap_or(false)
}

fn start_session(st: &State, def: &SessionDef) -> Result<()> {
    let dir = expand(&st.home, &def.dir);
    if !dir.is_dir() {
        bail!("directory does not exist: {}", dir.display());
    }
    let cfg_dir = session_config_dir(st, def);
    if def.isolated {
        prepare_config_dir(st, &cfg_dir)?;
    }
    let logged_in = has_credentials(&cfg_dir);
    let mut cmd: Vec<String> = vec!["env".into()];
    if def.isolated {
        cmd.push(format!("CLAUDE_CONFIG_DIR={}", cfg_dir.display()));
    }
    cmd.push(st.args.claude.clone());
    if def.resume && has_conversation(&cfg_dir, &dir) {
        cmd.push("--continue".into());
    }
    if def.skip_permissions {
        cmd.push("--dangerously-skip-permissions".into());
    }
    cmd.extend(def.extra_args.iter().cloned());
    if logged_in {
        cmd.push("--remote-control".into());
        cmd.push(def.name.clone());
    }
    tmux::new_session(&def.name, &dir, &cmd)?;
    let mut live = st.live.lock().unwrap();
    let l = live.entry(def.name.clone()).or_default();
    l.last_start = Some(Instant::now());
    l.rc_pending = !logged_in;
    l.limited = false;
    l.last_menu_answer = None;
    Ok(())
}

/// tmux session name -> process id of the Claude Code running anywhere under its panes.
fn claude_pids() -> HashMap<String, u32> {
    let panes = tmux::list_panes().unwrap_or_default();
    if panes.is_empty() {
        return HashMap::new();
    }
    // One `ps` for the whole machine (works on Linux and macOS).
    let Ok(out) = std::process::Command::new("ps").args(["-A", "-o", "pid=,ppid=,args="]).output() else {
        return HashMap::new();
    };
    let mut children: HashMap<u32, Vec<u32>> = HashMap::new();
    let mut is_claude: HashSet<u32> = HashSet::new();
    for line in String::from_utf8_lossy(&out.stdout).lines() {
        let mut it = line.split_whitespace();
        let (Some(pid), Some(ppid)) = (it.next().and_then(|p| p.parse().ok()), it.next().and_then(|p| p.parse().ok()))
        else {
            continue;
        };
        children.entry(ppid).or_default().push(pid);
        // The executable or its script argument is named claude (covers versioned
        // installs like ~/.local/share/claude/versions/x.y.z and node wrappers).
        if it.take(2).any(|arg| arg.contains("claude")) {
            is_claude.insert(pid);
        }
    }
    panes
        .into_iter()
        .filter_map(|(name, root)| {
            let mut stack = vec![root];
            let mut seen = 0;
            while let Some(p) = stack.pop() {
                if is_claude.contains(&p) {
                    return Some((name, p));
                }
                seen += 1;
                if seen > 500 {
                    break;
                }
                stack.extend(children.get(&p).into_iter().flatten().copied());
            }
            None
        })
        .collect()
}

/// One supervision pass: (re)start sessions, read screens, drive logins, push changes.
fn supervise(st: &State) {
    let defs_now = st.cfg.lock().unwrap().sessions.clone();
    let pids = claude_pids();
    let with_claude: HashSet<String> = pids.keys().cloned().collect();
    // Unmanaged tmux sessions only matter if they're running Claude Code.
    let running: Vec<tmux::Running> = tmux::list_sessions()
        .unwrap_or_default()
        .into_iter()
        .filter(|r| defs_now.iter().any(|d| d.name == r.name) || with_claude.contains(&r.name))
        .collect();
    let running_names: HashSet<&str> = running.iter().map(|r| r.name.as_str()).collect();
    let defs = st.cfg.lock().unwrap().sessions.clone();

    for def in &defs {
        if running_names.contains(def.name.as_str()) || !def.autostart || def.stopped {
            continue;
        }
        let recently = st
            .live
            .lock()
            .unwrap()
            .get(&def.name)
            .and_then(|l| l.last_start)
            .is_some_and(|t| t.elapsed() < RESTART_BACKOFF);
        if !recently {
            if let Err(e) = start_session(st, def) {
                eprintln!("starting {}: {e:#}", def.name);
                st.live.lock().unwrap().entry(def.name.clone()).or_default().last_start = Some(Instant::now());
            }
        }
    }

    let mut view = Vec::new();
    for r in &running {
        let screen = tmux::capture(&r.name, HISTORY).unwrap_or_default();
        let counts = Counts::of(&screen);
        let def = defs.iter().find(|d| d.name == r.name);

        let mut live = st.live.lock().unwrap();
        let l = live.entry(r.name.clone()).or_default();
        l.limit_base = l.limit_base.min(counts.limit); // screen cleared / scrolled away
        l.limited = counts.limit > l.limit_base;
        l.needs_login = NEEDS_LOGIN.is_match(&last_lines(&screen, 8))
            || def.is_some_and(|d| d.isolated && !has_credentials(&session_config_dir(st, d)));
        // The user asked for skip-permissions, so accept its confirmation screen
        // (its default answer is "No, exit").
        let menu_ok = l.last_menu_answer.is_none_or(|t| t.elapsed() > Duration::from_millis(2500));
        let answer = if !menu_ok {
            None
        } else if def.is_some_and(|d| d.skip_permissions) && live_menu(&screen, &BYPASS) {
            Some(&*BYPASS)
        } else if def.is_some() && live_menu(&screen, &TRUST) {
            Some(&*TRUST)
        } else if live_menu(&screen, &COPY_TO_ACCOUNT) {
            Some(&*COPY_TO_ACCOUNT)
        } else if COPY_CONFIRM.is_match(&last_lines(&screen, 8)) && live_menu(&screen, &CONTINUE_OPTION) {
            Some(&*CONTINUE_OPTION)
        } else {
            None
        };
        if let Some(option) = answer {
            l.last_menu_answer = Some(Instant::now());
            let _ = choose(&r.name, &screen, option);
        }
        // Watchdog: managed sessions are meant to be on claude.ai. If one has had no Remote
        // Control connection for a minute (a move the daemon lost track of in a restart, a
        // dropped connection, ...), reconnect it. At most every 30 minutes, so a session
        // that can't connect (e.g. an org policy) isn't typed into forever.
        if def.is_some() && !l.needs_login && !l.rc_want && l.login.is_none() && l.settle_until.is_none() {
            if bridge_id(st, &r.name, def, &pids) == Some(None) {
                let since = *l.rc_missing_since.get_or_insert_with(Instant::now);
                let due = l.rc_watchdog_at.is_none_or(|t| t.elapsed() > Duration::from_secs(1800));
                if since.elapsed() > Duration::from_secs(60) && due {
                    l.rc_watchdog_at = Some(Instant::now());
                    request_rc(&r.name, l);
                }
            } else {
                l.rc_missing_since = None;
            }
        }
        drive_rc(st, &r.name, l, &screen, def, &pids);
        // Also catches sessions that were copied before the daemon knew to rename them.
        if l.rename_to.is_none()
            && l.renamed_at.is_none_or(|t| t.elapsed() > Duration::from_secs(300))
            && !l.rc_want && l.login.is_none() && record_name(st, &r.name, def, &pids).is_some_and(|n| is_branch_name(&n)) {
            l.rename_to = Some(rc_name(st, &r.name, def));
        }
        if l.rename_to.is_some() && l.login.is_none() {
            let tail = last_lines(&screen, 8);
            let idle = !BUSY.is_match(&tail) && !MENU_FOOTER.is_match(&tail) && !tail.to_lowercase().contains("enter to select");
            if idle {
                let n = l.rename_to.take().unwrap();
                l.renamed_at = Some(Instant::now());
                let _ = tmux::type_line(&r.name, &format!("/rename {n}"));
            }
        }
        drive_login(st, &r.name, l, &screen, counts, def);
        // A moved session that had stopped at its usage limit picks up where it left off.
        if l.resume_at.is_some_and(|t| Instant::now() >= t) && !l.rc_want && l.login.is_none() {
            l.resume_at = None;
            let _ = tmux::type_line(&r.name, "continue");
        }

        // What the session is actually signed in to beats what the last move recorded: a
        // login can end on another account than the one asked for.
        let cfg_dir = match def {
            Some(d) if d.isolated => Some(session_config_dir(st, d)),
            _ => pids.get(&r.name).and_then(|p| process_config_dir(*p)),
        };
        let signed_in = if l.needs_login || l.login.is_some() { None } else { signed_in_email(&claude_json(st, cfg_dir.as_deref())) };
        view.push(SessionInfo {
            id: r.name.clone(),
            name: r.name.clone(),
            account: signed_in.or_else(|| def.and_then(|d| d.account.clone())).or_else(|| l.account.clone()).unwrap_or_else(|| {
                if l.needs_login { "not logged in" } else { "unknown" }.into()
            }),
            cwd: def.map(|d| d.dir.clone()).unwrap_or_else(|| r.path.clone()),
            started_at: r.created,
            running: true,
            mode: SessionMode::Terminal,
            limited: l.limited,
            logging_in: l.login.is_some(),
            managed: def.is_some(),
            autostart: def.is_some_and(|d| d.autostart && !d.stopped),
            needs_login: l.needs_login,
            resume: def.is_some_and(|d| d.resume),
            skip_permissions: def.is_some_and(|d| d.skip_permissions),
        });
    }
    for def in defs.iter().filter(|d| !running_names.contains(d.name.as_str())) {
        view.push(SessionInfo {
            id: def.name.clone(),
            name: def.name.clone(),
            account: def.account.clone().unwrap_or_else(|| "unknown".into()),
            cwd: def.dir.clone(),
            started_at: 0,
            running: false,
            mode: SessionMode::Terminal,
            limited: false,
            logging_in: false,
            managed: true,
            autostart: def.autostart && !def.stopped,
            needs_login: false,
            resume: def.resume,
            skip_permissions: def.skip_permissions,
        });
    }
    view.sort_by(|a, b| a.name.cmp(&b.name));

    // Tells deploy/update-daemon.sh to hold the restart until no move is signing in.
    let marker = st.home.join(".config/rustyclaude/login-active");
    if view.iter().any(|s| s.logging_in) {
        if !marker.exists() {
            let _ = std::fs::write(&marker, b"");
        }
    } else if marker.exists() {
        let _ = std::fs::remove_file(&marker);
    }

    let changed = {
        let mut cur = st.view.lock().unwrap();
        let changed = serde_json::to_string(&*cur).ok() != serde_json::to_string(&view).ok();
        *cur = view.clone();
        changed
    };
    if changed {
        let _ = st.notify.send(DaemonMsg::Sessions { sessions: view });
    }
}

/// Types /remote-control and remembers it, so its confirmation menu gets answered.
/// Passes the tmux session name, the same name `--remote-control <name>` uses at
/// start, so the session keeps one name in claude.ai across restarts and moves.
fn request_rc(_name: &str, l: &mut Live) {
    l.rc_want = true;
    l.rc_tries = 0;
    l.rc_requested = None;
    l.rc_since = Some(Instant::now());
}

/// Claude Code's Remote Control session id for the session's process, from its record
/// (<config>/sessions/<pid>.json). Outer None: no record to read.
fn bridge_id(st: &State, name: &str, def: Option<&SessionDef>, pids: &HashMap<String, u32>) -> Option<Option<String>> {
    let pid = *pids.get(name)?;
    let cfg_dir = match def {
        Some(d) => session_config_dir(st, d),
        None => process_config_dir(pid).unwrap_or_else(|| {
            std::env::var_os("CLAUDE_CONFIG_DIR").map(PathBuf::from).unwrap_or_else(|| st.home.join(".claude"))
        }),
    };
    let rec: serde_json::Value =
        serde_json::from_str(&std::fs::read_to_string(cfg_dir.join("sessions").join(format!("{pid}.json"))).ok()?).ok()?;
    Some(rec["bridgeSessionId"].as_str().filter(|s| !s.is_empty()).map(str::to_string))
}

/// Keeps working until Remote Control is really connected, under the account the session
/// is signed in to now. Typing /remote-control once isn't enough: it's lost while Claude
/// is busy or a prompt is open, and a connection left over from before a move only gets
/// a "Disconnect / Continue" menu, not a new connection.
fn drive_rc(st: &State, name: &str, l: &mut Live, screen: &str, def: Option<&SessionDef>, pids: &HashMap<String, u32>) {
    if !l.rc_want || l.login.is_some() || l.settle_until.is_some() {
        return;
    }
    let now = Instant::now();
    if l.rc_since.is_some_and(|t| t.elapsed() > Duration::from_secs(600)) {
        eprintln!("{name}: Remote Control didn't connect in 10 minutes; giving up");
        l.rc_want = false;
        l.resume_after_rc = false;
        return;
    }
    let tail = last_lines(screen, 8);
    // The footer's "/rc" (not "/rc reconnecting" or "/rc failed") means connected.
    let footer_on = last_lines(screen, 2).lines().any(|ln| ln.trim_end().ends_with("/rc"));
    let connected = match bridge_id(st, name, def, pids) {
        // Claude Code's record is the authority; the footer can be pushed off the bottom
        // line (workflow progress, background tasks).
        // Only a connection made by our own /remote-control <name> counts: one Claude Code
        // made by itself has the default title.
        Some(Some(b)) => l.rc_tries > 0 && l.rc_old_bridge.as_deref() != Some(b.as_str()),
        Some(None) => false,
        None => l.rc_tries > 0 && footer_on,
    };
    let recent = l.rc_requested.is_some_and(|t| t.elapsed() < Duration::from_secs(4));
    if connected {
        if RC_ON_MENU.is_match(&tail) {
            let _ = tmux::key(name, "Escape");
        }
        l.rc_want = false;
        l.rc_requested = None;
        // Copying to the new account renamed the session ("… (Branch)"), and that's the
        // name claude.ai shows: give it back the name it had.
        if record_name(st, name, def, pids).is_some_and(|n| is_branch_name(&n)) {
            l.rename_to = Some(l.rc_name.clone().unwrap_or_else(|| rc_name(st, name, def)));
        }
        l.rc_name = None;
        l.rc_old_bridge = None;
        if std::mem::take(&mut l.resume_after_rc) {
            l.resume_at = Some(now + Duration::from_secs(8));
        }
        return;
    }
    if recent {
        return;
    }
    if RC_ON_MENU.is_match(&tail) {
        l.rc_requested = Some(now);
        let stale = matches!(bridge_id(st, name, def, pids), Some(Some(b)) if l.rc_old_bridge.as_deref() == Some(b.as_str()));
        if stale {
            // On, but with the old account's connection: drop it, then reconnect.
            let _ = choose(name, screen, &RC_ON_MENU);
        } else {
            // Nothing to fix from this menu; close it and try again later.
            let _ = tmux::key(name, "Escape");
        }
    } else if RC_YES_NO.is_match(&tail) {
        l.rc_requested = Some(now);
        let _ = tmux::type_line(name, "y");
    } else if RC_ENABLE.is_match(&tail) && tail.lines().any(|ln| CURSOR.is_match(ln)) {
        l.rc_requested = Some(now);
        let _ = choose(name, screen, &RC_ENABLE);
    } else {
        // Type it only when nothing else is on screen: while Claude is working or a prompt
        // is open, the keystrokes get queued as a message or swallowed by the prompt.
        let idle = !BUSY.is_match(&tail)
            && !MENU_FOOTER.is_match(&tail)
            && !tail.to_lowercase().contains("enter to select")
            && !tail.to_lowercase().contains("esc to close");
        let due = l.rc_requested.is_none_or(|t| t.elapsed() > Duration::from_secs(20));
        if idle && due {
            let rc = l.rc_name.clone().unwrap_or_else(|| rc_name(st, name, def));
            // The copy to a new account is named "… (Branch)": rename it first, so the
            // conversation and claude.ai both carry the right name.
            if record_name(st, name, def, pids).is_some_and(|n| is_branch_name(&n)) {
                l.rc_requested = Some(now - Duration::from_secs(16));
                l.renamed_at = Some(now);
                let _ = tmux::type_line(name, &format!("/rename {rc}"));
                return;
            }
            // claude.ai takes its title from the session's name when the connection is made,
            // so one made before the rename (Claude Code reconnecting by itself after the
            // copy) shows "Chat on <host>": drop it and connect again.
            if let Some(Some(b)) = bridge_id(st, name, def, pids) {
                l.rc_old_bridge = Some(b);
            }
            // The session's name is right by now, and gives claude.ai its title: no argument.
            // (Newer Claude Code sends /remote-control's argument to Claude as a message.)
            if record_name(st, name, def, pids).as_deref() != Some(rc.as_str()) && l.renamed_at.is_none_or(|t| t.elapsed() > Duration::from_secs(60)) {
                l.rc_requested = Some(now - Duration::from_secs(16));
                l.renamed_at = Some(now);
                let _ = tmux::type_line(name, &format!("/rename {rc}"));
                return;
            }
            l.rc_tries += 1;
            l.rc_requested = Some(now);
            let _ = tmux::type_line(name, "/remote-control");
        }
    }
}

/// The name Remote Control should use after a move, so claude.ai shows the session under
/// the name it had on the old account: one the user gave it (/rename, --name) wins; managed
/// sessions were started as `--remote-control <tmux name>`; others were named by Claude Code
/// after the conversation.
fn is_branch_name(n: &str) -> bool {
    n.trim_end().ends_with("(Branch)")
}

/// The session's current name in Claude Code's record.
fn record_name(st: &State, name: &str, def: Option<&SessionDef>, pids: &HashMap<String, u32>) -> Option<String> {
    let pid = *pids.get(name)?;
    let cfg_dir = match def {
        Some(d) => session_config_dir(st, d),
        None => process_config_dir(pid).unwrap_or_else(|| {
            std::env::var_os("CLAUDE_CONFIG_DIR").map(PathBuf::from).unwrap_or_else(|| st.home.join(".claude"))
        }),
    };
    let rec: serde_json::Value =
        serde_json::from_str(&std::fs::read_to_string(cfg_dir.join("sessions").join(format!("{pid}.json"))).ok()?).ok()?;
    rec["name"].as_str().map(str::to_string)
}

fn rc_name(st: &State, name: &str, def: Option<&SessionDef>) -> String {
    match (conversation_title(st, name, def), def) {
        (Some((true, title)), _) => title,
        (_, Some(_)) | (None, None) => name.to_string(),
        (Some((false, title)), None) => title,
    }
}

/// (set by the user, title) of the conversation running in tmux session `name`, from Claude
/// Code's record of its process (<config>/sessions/<pid>.json) and the conversation's
/// custom-title / ai-title entries.
fn conversation_title(st: &State, name: &str, def: Option<&SessionDef>) -> Option<(bool, String)> {
    let pid = *claude_pids().get(name)?;
    let cfg_dir = match def {
        Some(d) => session_config_dir(st, d),
        None => process_config_dir(pid).unwrap_or_else(|| {
            std::env::var_os("CLAUDE_CONFIG_DIR").map(PathBuf::from).unwrap_or_else(|| st.home.join(".claude"))
        }),
    };
    let clean = |t: &str| -> Option<String> {
        let t: String = t.chars().filter(|c| !c.is_control()).take(80).collect();
        let t = t.trim();
        (!t.is_empty()).then(|| t.to_string())
    };
    let rec: serde_json::Value =
        serde_json::from_str(&std::fs::read_to_string(cfg_dir.join("sessions").join(format!("{pid}.json"))).ok()?).ok()?;
    // Copying a session to another account names the copy "<something> (Branch)" as if the
    // user had: not a name to keep.
    let branch_name = rec["name"].as_str().is_some_and(is_branch_name);
    if rec["nameSource"] == "user" && !branch_name {
        if let Some(n) = rec["name"].as_str().and_then(clean) {
            return Some((true, n));
        }
    }
    let (id, cwd) = (rec["sessionId"].as_str()?, rec["cwd"].as_str()?);
    let log = std::fs::read_to_string(cfg_dir.join("projects").join(project_key(Path::new(cwd))).join(format!("{id}.jsonl"))).ok()?;
    let (mut custom, mut ai) = (None, None);
    for line in log.lines().filter(|l| l.contains("-title\"")) {
        let Ok(v) = serde_json::from_str::<serde_json::Value>(line) else { continue };
        match v["type"].as_str() {
            Some("custom-title") => custom = v["customTitle"].as_str().and_then(clean),
            Some("ai-title") => ai = v["aiTitle"].as_str().and_then(clean),
            _ => {}
        }
    }
    custom.map(|t| (true, t)).or(ai.map(|t| (false, t)))
}

/// The account a Claude Code config is signed in to (oauthAccount.emailAddress in its
/// .claude.json), cached by modification time: the file is large and read every pass.
fn signed_in_email(json: &Path) -> Option<String> {
    static CACHE: LazyLock<Mutex<HashMap<PathBuf, (std::time::SystemTime, Option<String>)>>> = LazyLock::new(Default::default);
    let mtime = std::fs::metadata(json).and_then(|m| m.modified()).ok()?;
    let mut cache = CACHE.lock().unwrap();
    if let Some((t, email)) = cache.get(json) {
        if *t == mtime {
            return email.clone();
        }
    }
    let email = std::fs::read_to_string(json)
        .ok()
        .and_then(|t| serde_json::from_str::<serde_json::Value>(&t).ok())
        .and_then(|v| v["oauthAccount"]["emailAddress"].as_str().map(String::from));
    cache.insert(json.to_path_buf(), (mtime, email.clone()));
    email
}

/// Where Claude Code keeps .claude.json for a config dir: inside it when the dir was set
/// with CLAUDE_CONFIG_DIR (always for isolated sessions), else next to ~/.claude.
fn claude_json(st: &State, cfg_dir: Option<&Path>) -> PathBuf {
    match cfg_dir {
        Some(d) => d.join(".claude.json"),
        None => match std::env::var_os("CLAUDE_CONFIG_DIR") {
            Some(d) => PathBuf::from(d).join(".claude.json"),
            None => st.home.join(".claude.json"),
        },
    }
}

/// CLAUDE_CONFIG_DIR of a running process (Linux only).
fn process_config_dir(pid: u32) -> Option<PathBuf> {
    let env = std::fs::read(format!("/proc/{pid}/environ")).ok()?;
    env.split(|b| *b == 0)
        .find_map(|kv| kv.strip_prefix(b"CLAUDE_CONFIG_DIR=".as_slice()))
        .map(|v| PathBuf::from(String::from_utf8_lossy(v).into_owned()))
}

/// A select menu containing `option` is what the session is waiting on right now:
/// it's at the bottom of the screen, with the cursor and the "Enter to confirm" footer.
fn live_menu(screen: &str, option: &Regex) -> bool {
    let tail = last_lines(screen, 8);
    let lines: Vec<&str> = tail.lines().collect();
    let footer_at_bottom = lines.iter().rev().take(2).any(|l| MENU_FOOTER.is_match(l));
    let Some(opt) = lines.iter().rposition(|l| option.is_match(l)) else { return false };
    let cursor_in_menu = lines[..lines.len()].iter().enumerate().any(|(i, l)| CURSOR.is_match(l) && i + 6 >= opt && i <= opt + 6);
    footer_at_bottom && cursor_in_menu
}

/// Selects the menu option matching `option` (moving from the highlighted line) and
/// confirms it. Only looks at the bottom of the screen, where the live menu is.
fn choose(name: &str, screen: &str, option: &Regex) -> Result<()> {
    let tail = last_lines(screen, 8);
    let lines: Vec<&str> = tail.lines().collect();
    let target = lines.iter().rposition(|l| option.is_match(l)).context("option not on screen")?;
    let cursor = lines.iter().rposition(|l| CURSOR.is_match(l)).unwrap_or(target);
    let (key, steps) = if target >= cursor { ("Down", target - cursor) } else { ("Up", cursor - target) };
    for _ in 0..steps.min(10) {
        tmux::key(name, key)?;
        std::thread::sleep(Duration::from_millis(120));
    }
    std::thread::sleep(Duration::from_millis(150));
    tmux::enter(name)
}

fn last_lines(s: &str, n: usize) -> String {
    let lines: Vec<&str> = s.lines().filter(|l| !l.trim().is_empty()).collect();
    lines[lines.len().saturating_sub(n)..].join("\n")
}

/// Advances an in-progress /login, or the settling period after one.
fn drive_login(st: &State, name: &str, l: &mut Live, screen: &str, c: Counts, def: Option<&SessionDef>) {
    let now = Instant::now();

    if let Some(login) = l.login.as_mut() {
        let b = login.base;
        if !login.typed {
            // Typed while Claude is working, /login would wait in the queue until the turn
            // ends. Stop the turn (the session continues after the move), then sign in.
            let busy = BUSY.is_match(&last_lines(screen, 8));
            if busy && login.interrupted.is_none_or(|t| t.elapsed() > Duration::from_secs(5)) {
                login.interrupted = Some(now);
                login.resume = true;
                let _ = tmux::key(name, "Escape");
            } else if !busy {
                login.typed = true;
                let _ = tmux::type_line(name, "/login");
            }
            return;
        }
        if !login.url_sent {
            // Answer each new method menu / first-run prompt with Enter (the default choice).
            if c.method.saturating_sub(b.method) > login.method_enters {
                login.method_enters += 1;
                let _ = tmux::enter(name);
                return;
            }
            if c.prompts.saturating_sub(b.prompts) > login.prompt_enters {
                login.prompt_enters += 1;
                let _ = tmux::enter(name);
                return;
            }
            if let Some(url) = OAUTH_URL.find_iter(screen).map(|m| m.as_str()).find(|u| !login.baseline_urls.contains(*u)) {
                login.url_sent = true;
                let _ = st.notify.send(DaemonMsg::LoginUrl { session: name.into(), url: url.into() });
            }
        } else if !login.code_prompted && c.paste > b.paste {
            login.code_prompted = true;
            st.status(name, "waiting_code", None);
        }

        if login.url_sent && c.ok > b.ok {
            let account = login.account.clone();
            l.rc_name = Some(std::mem::take(&mut login.rc_name));
            l.resume_after_rc = login.resume;
            l.rc_old_bridge = login.old_bridge.take();
            l.login = None;
            l.limit_base = c.limit; // old "limit reached" text no longer counts
            l.limited = false;
            l.settle_until = Some(now + Duration::from_secs(20));
            l.settle_started = Some(now);
            // /login disconnects Remote Control ("Login successful. Remote Control
            // disconnected."), so always turn it back on, now under the new account.
            l.rc_pending = true;
            l.settle_base = c.prompts;
            l.settle_enters = 0;
            // Older Claude Code versions wait on "Press Enter to continue" here.
            if last_lines(screen, 6).to_lowercase().contains("press enter to continue") {
                let _ = tmux::enter(name);
            }
            let _ = tmux::restore_size(name);
            if def.is_some() {
                st.update_def(name, |d| d.account = Some(account.clone()));
            }
            l.account = Some(account);
            st.status(name, "success", None);
        } else if c.failed > b.failed {
            l.login = None;
            let _ = tmux::restore_size(name);
            st.status(name, "failed", Some("Claude Code reported a login error".into()));
        } else if login.started.elapsed() > LOGIN_TIMEOUT {
            l.login = None;
            let _ = tmux::key(name, "Escape");
            let _ = tmux::restore_size(name);
            st.status(name, "failed", Some(format!("timed out. The session's screen ends with:\n{}", last_lines(screen, 6))));
        }
        return;
    }

    if let Some(until) = l.settle_until {
        // settle_base already includes the "Press Enter to continue" answered on success;
        // each newer prompt (trust folder, theme, ...) gets one Enter.
        let new_prompts = c.prompts.saturating_sub(l.settle_base);
        if new_prompts > l.settle_enters {
            l.settle_enters += 1;
            l.last_settle_enter = Some(now);
            let _ = tmux::enter(name);
        } else if now > until
            || (l.rc_pending
                && l.settle_started.is_some_and(|t| t.elapsed() > Duration::from_secs(3))
                && l.last_settle_enter.is_none_or(|t| t.elapsed() > Duration::from_secs(4)))
        {
            l.settle_until = None;
            if l.rc_pending {
                // Logged in now: turn on Remote Control (it was started without it).
                l.rc_pending = false;
                request_rc(name, l);
            }
        }
    }
}

fn login_start(st: &State, name: &str, account: String) -> Result<()> {
    if !tmux::exists(name) {
        bail!("session '{name}' is not running");
    }
    let screen = tmux::capture(name, HISTORY).unwrap_or_default();
    let baseline_urls = OAUTH_URL.find_iter(&screen).map(|m| m.as_str().to_string()).collect();
    let base = Counts::of(&screen);
    // A session that has never logged in is sitting in first-run setup / the login screen.
    let fresh = st.def(name).is_some_and(|d| d.isolated && !has_credentials(&session_config_dir(st, &d)));
    let at_login_screen = fresh || LOGIN_METHOD.is_match(&last_lines(&screen, 8));
    let rc = rc_name(st, name, st.def(name).as_ref());
    let old_bridge = bridge_id(st, name, st.def(name).as_ref(), &claude_pids()).flatten();
    {
        let mut live = st.live.lock().unwrap();
        let l = live.entry(name.to_string()).or_default();
        if l.login.is_some() {
            bail!("a login is already in progress for '{name}'");
        }
        let resume = l.limited;
        l.login = Some(Login {
            account,
            started: Instant::now(),
            baseline_urls,
            // Never logged in: everything on screen (theme picker, login menu, …) is live
            // and needs answering. Otherwise only prompts that appear from now on count.
            base: if fresh {
                Counts { limit: base.limit, ..Counts::default() }
            } else if at_login_screen {
                Counts { method: base.method.saturating_sub(1), ..base }
            } else {
                base
            },
            method_enters: 0,
            prompt_enters: 0,
            url_sent: false,
            code_prompted: false,
            rc_name: rc,
            resume,
            typed: at_login_screen,
            interrupted: None,
            old_bridge,
        });
    }
    // Wide window so the sign-in URL isn't wrapped across lines.
    tmux::widen(name)?;
    // /login is typed by drive_login, once the session isn't busy.
    Ok(())
}

fn login_cancel(st: &State, name: &str) {
    let had = st.live.lock().unwrap().get_mut(name).and_then(|l| l.login.take()).is_some();
    if had {
        let _ = tmux::key(name, "Escape");
        let _ = tmux::restore_size(name);
        st.status(name, "failed", Some("cancelled".into()));
    }
}

/// Starts deploy/update-daemon.sh from the checkout this daemon was built in, outside
/// the daemon's own service so the restart at its end doesn't cut it off.
fn start_update() -> Result<()> {
    let exe = std::env::current_exe()?;
    // <repo>/target/release/rustyclaude-daemon
    let repo = exe.ancestors().nth(3).context("can't locate the checkout")?;
    let script = repo.join("deploy/update-daemon.sh");
    anyhow::ensure!(script.exists(), "{} not found", script.display());
    let unit = std::process::Command::new("systemctl")
        .args(["--user", "start", "--no-block", "rustyclaude-update.service"])
        .status();
    if unit.is_ok_and(|s| s.success()) {
        return Ok(());
    }
    // Installed before the update service existed.
    std::process::Command::new("systemd-run")
        .args(["--user", "--collect", "--unit", "rustyclaude-update-now"])
        .arg(&script)
        .status()
        .context("systemd-run")?;
    Ok(())
}

/// What the daemon knows about a session's sign-in and Remote Control, and the end of
/// its screen: for working out why a move didn't come back on claude.ai.
fn diagnose(st: &State, name: &str) -> String {
    let def = st.def(name);
    let pids = claude_pids();
    let screen = tmux::capture(name, HISTORY).unwrap_or_default();
    let ago = |t: Option<Instant>| t.map_or("-".to_string(), |t| format!("{}s ago", t.elapsed().as_secs()));
    let mut out = format!(
        "pid: {:?}\nbridge now: {:?}\n",
        pids.get(name),
        bridge_id(st, name, def.as_ref(), &pids)
    );
    if let Some(l) = st.live.lock().unwrap().get(name) {
        out += &format!(
            "login running: {}\nsettling: {}\nrc_pending: {}\nrc_want: {} (tries {}, since {}, last typed {})\nold bridge: {:?}\nresume_after_rc: {}\n",
            l.login.is_some(),
            l.settle_until.is_some(),
            l.rc_pending,
            l.rc_want,
            l.rc_tries,
            ago(l.rc_since),
            ago(l.rc_requested),
            l.rc_old_bridge,
            l.resume_after_rc,
        );
    }
    out + "--- screen ---\n" + &last_lines(&screen, 30)
}

fn action(st: &State, name: &str, action: &str) -> Result<()> {
    match action {
        "update_daemon" => start_update()?,
        "start" => {
            st.update_def(name, |d| d.stopped = false);
            let def = st.def(name).context("not a managed session")?;
            if !tmux::exists(name) {
                start_session(st, &def)?;
            }
        }
        "stop" => {
            st.update_def(name, |d| d.stopped = true);
            login_cancel(st, name);
            tmux::kill(name)?;
        }
        "restart" => {
            let def = st.def(name).context("not a managed session")?;
            login_cancel(st, name);
            let _ = tmux::kill(name);
            st.update_def(name, |d| d.stopped = false);
            start_session(st, &def)?;
        }
        "manage" => {
            if st.def(name).is_some() {
                return Ok(());
            }
            let r = tmux::list_sessions()?.into_iter().find(|r| r.name == name).context("no such tmux session")?;
            let account = st.live.lock().unwrap().get(name).and_then(|l| l.account.clone());
            // Keep its current config (whatever it was started with); it keeps running as-is.
            st.cfg.lock().unwrap().sessions.push(SessionDef {
                name: name.into(),
                dir: r.path,
                account,
                autostart: true,
                stopped: false,
                isolated: false,
                resume: true,
                skip_permissions: false,
                extra_args: vec![],
            });
            st.save();
        }
        "unmanage" => {
            st.cfg.lock().unwrap().sessions.retain(|d| d.name != name);
            st.save();
        }
        "autostart_on" => {
            st.update_def(name, |d| {
                d.autostart = true;
                d.stopped = false;
            });
        }
        "autostart_off" => {
            st.update_def(name, |d| d.autostart = false);
        }
        "remote_control" => {
            let mut live = st.live.lock().unwrap();
            request_rc(name, live.entry(name.to_string()).or_default());
        }
        "resume_on" | "resume_off" => {
            st.update_def(name, |d| d.resume = action == "resume_on");
        }
        "skip_on" | "skip_off" => {
            st.update_def(name, |d| d.skip_permissions = action == "skip_on");
        }
        other => bail!("unknown action '{other}'"),
    }
    Ok(())
}

fn create_session(
    st: &State,
    name: Option<String>,
    cwd: String,
    resume: bool,
    skip_permissions: bool,
) -> Result<SessionInfo> {
    let dir = expand(&st.home, &cwd);
    if !dir.is_dir() {
        bail!("directory does not exist: {}", dir.display());
    }
    let name = name
        .filter(|n| !n.trim().is_empty())
        .or_else(|| dir.file_name().map(|f| f.to_string_lossy().into_owned()))
        .unwrap_or_default()
        .trim()
        .to_string();
    if !valid_name(&name) {
        bail!("session names may only use letters, digits, - and _ ('{name}')");
    }
    if st.def(&name).is_some() || tmux::exists(&name) {
        bail!("a session named '{name}' already exists");
    }
    let def = SessionDef {
        name: name.clone(),
        dir: cwd.trim().to_string(),
        account: None,
        autostart: true,
        stopped: false,
        isolated: true,
        resume,
        skip_permissions,
        extra_args: vec![],
    };
    st.cfg.lock().unwrap().sessions.push(def.clone());
    st.save();
    start_session(st, &def)?;
    Ok(SessionInfo {
        id: name.clone(),
        name,
        account: "not logged in".into(),
        cwd: def.dir,
        started_at: 0,
        running: true,
        mode: SessionMode::Terminal,
        limited: false,
        logging_in: false,
        managed: true,
        autostart: true,
        needs_login: true,
        resume,
        skip_permissions,
    })
}

// ---- file preview (kept for a future UI) ------------------------------------------------

fn read_file(st: &State, path: &str) -> Result<(PathBuf, Vec<u8>)> {
    let p = expand(&st.home, path);
    let meta = std::fs::metadata(&p).with_context(|| format!("{}", p.display()))?;
    if !meta.is_file() || meta.len() > proto::MAX_FILE_BYTES {
        bail!("not a previewable file: {}", p.display());
    }
    Ok((p.clone(), std::fs::read(&p)?))
}

// ---- websocket -----------------------------------------------------------------

async fn handle(stream: TcpStream, st: Arc<State>) -> Result<()> {
    let ws = tokio_tungstenite::accept_async(stream).await?;
    let (mut sink, mut source) = ws.split();
    let (out, mut out_rx) = mpsc::unbounded_channel::<DaemonMsg>();
    let writer = tokio::spawn(async move {
        while let Some(m) = out_rx.recv().await {
            if sink.send(Message::text(serde_json::to_string(&m).expect("serializable"))).await.is_err() {
                break;
            }
        }
        let _ = sink.close().await;
    });

    let mut notify_task = None;
    while let Some(frame) = source.next().await {
        let text = match frame? {
            Message::Text(t) => t,
            Message::Close(_) => break,
            _ => continue,
        };
        let msg: ClientMsg = match serde_json::from_str(text.as_str()) {
            Ok(m) => m,
            Err(e) => {
                let _ = out.send(DaemonMsg::Error { message: format!("bad message: {e}") });
                continue;
            }
        };
        if notify_task.is_none() {
            match msg {
                ClientMsg::Hello { token, protocol } if token == st.args.token => {
                    if protocol != proto::PROTOCOL_VERSION {
                        let _ = out.send(DaemonMsg::Error {
                            message: format!(
                                "protocol mismatch: app v{protocol}, daemon v{} (update both)",
                                proto::PROTOCOL_VERSION
                            ),
                        });
                        break;
                    }
                    let _ = out.send(DaemonMsg::Welcome { host: st.host.clone(), protocol: proto::PROTOCOL_VERSION });
                    let mut rx = st.notify.subscribe();
                    let out2 = out.clone();
                    notify_task = Some(tokio::spawn(async move {
                        loop {
                            match rx.recv().await {
                                Ok(m) => {
                                    if out2.send(m).is_err() {
                                        break;
                                    }
                                }
                                Err(broadcast::error::RecvError::Lagged(_)) => continue,
                                Err(_) => break,
                            }
                        }
                    }));
                    continue;
                }
                _ => {
                    let _ = out.send(DaemonMsg::Error { message: "authentication failed".into() });
                    break;
                }
            }
        }

        // tmux calls block; keep them off the async runtime.
        let st2 = st.clone();
        let out2 = out.clone();
        tokio::task::spawn_blocking(move || {
            let r: Result<()> = (|| {
                match msg {
                    ClientMsg::Hello { .. } => {}
                    ClientMsg::ListSessions => {
                        let _ = out2.send(DaemonMsg::Sessions { sessions: st2.view.lock().unwrap().clone() });
                    }
                    ClientMsg::ListAccounts => {
                        let _ = out2.send(DaemonMsg::Accounts { accounts: vec![] });
                    }
                    ClientMsg::StartSession { cwd, name, resume, skip_permissions, .. } => {
                        let info =
                            create_session(&st2, name, cwd, resume.unwrap_or(true), skip_permissions.unwrap_or(false))?;
                        let _ = out2.send(DaemonMsg::SessionStarted { session: info });
                    }
                    ClientMsg::SessionAction { session, action: a } if a == "diagnose" => {
                        let _ = out2.send(DaemonMsg::File {
                            request: "diagnose".into(),
                            path: session.clone(),
                            mime: "text/plain".into(),
                            data: proto::encode(diagnose(&st2, &session).as_bytes()),
                        });
                    }
                    ClientMsg::SessionAction { session, action: a } => action(&st2, &session, &a)?,
                    ClientMsg::LoginStart { session, account } => {
                        // Report the failure against the session, so the app can move on to the
                        // next queued move. Not when another login is running: that one isn't over.
                        let busy = st2.live.lock().unwrap().get(&session).is_some_and(|l| l.login.is_some());
                        if let Err(e) = login_start(&st2, &session, account) {
                            if busy {
                                return Err(e);
                            }
                            st2.status(&session, "failed", Some(format!("{e:#}")));
                        }
                    }
                    ClientMsg::LoginCode { session, code } => {
                        let active = st2.live.lock().unwrap().get(&session).is_some_and(|l| l.login.is_some());
                        if !active {
                            bail!("no login in progress for '{session}'");
                        }
                        tmux::type_line(&session, code.trim())?;
                    }
                    ClientMsg::LoginCancel { session } => login_cancel(&st2, &session),
                    ClientMsg::Command { session, line } => tmux::type_line(&session, &line)?,
                    ClientMsg::Kill { session } => action(&st2, &session, "stop")?,
                    ClientMsg::ReadFile { request, path, .. } => {
                        let _ = out2.send(match read_file(&st2, &path) {
                            Ok((p, data)) => DaemonMsg::File {
                                request,
                                path: p.display().to_string(),
                                mime: "application/octet-stream".into(),
                                data: proto::encode(&data),
                            },
                            Err(e) => DaemonMsg::FileError { request, message: format!("{e:#}") },
                        });
                    }
                    ClientMsg::Attach { .. }
                    | ClientMsg::Detach { .. }
                    | ClientMsg::Input { .. }
                    | ClientMsg::Resize { .. }
                    | ClientMsg::SendChat { .. } => bail!("not supported by this daemon (use tmux attach)"),
                }
                Ok(())
            })();
            if let Err(e) = r {
                let _ = out2.send(DaemonMsg::Error { message: format!("{e:#}") });
            }
        });
    }

    if let Some(t) = notify_task {
        t.abort();
    }
    drop(out);
    let _ = writer.await;
    Ok(())
}
