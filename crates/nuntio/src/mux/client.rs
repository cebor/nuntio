//! The herdr and tmux commands nuntio runs, each with the parser of its
//! output, behind one seam (`Runner`) that runs a command line: real
//! processes, or a script in tests.

use std::time::Duration;

use super::herdr::{self, Agent, HerdrSession, Machine};
use super::keys::{self, Bindings};
use super::tmux::{self, TmuxSession};
use super::{Target, Tool};

/// How long a multiplexer command may take.
const COMMAND_TIMEOUT: Duration = Duration::from_secs(5);
/// How long asking a multiplexer for its focused pane's directory may take.
const DIR_TIMEOUT: Duration = Duration::from_secs(2);
/// How long `git` may take to find the repository.
const GIT_TIMEOUT: Duration = Duration::from_secs(2);

/// Runs `program args` in `target`; `None` when it fails or times out.
pub trait Runner: Sync {
    fn run(
        &self,
        target: &Target,
        program: &str,
        args: &[&str],
        timeout: Duration,
    ) -> Option<String>;
}

/// Real processes, here or through `wsl.exe --exec`.
pub struct Process;

impl Runner for Process {
    fn run(
        &self,
        target: &Target,
        program: &str,
        args: &[&str],
        timeout: Duration,
    ) -> Option<String> {
        super::run::run(target, program, args, timeout)
    }
}

/// herdr's or tmux's client `program` in `target`.
pub struct Client<'a> {
    runner: &'a dyn Runner,
    target: &'a Target,
    program: &'a str,
}

impl<'a> Client<'a> {
    pub fn new(runner: &'a dyn Runner, target: &'a Target, program: &'a str) -> Self {
        Self {
            runner,
            target,
            program,
        }
    }

    pub fn target(&self) -> &Target {
        self.target
    }

    pub fn program(&self) -> &str {
        self.program
    }

    fn run(&self, args: &[&str], timeout: Duration) -> Option<String> {
        self.runner.run(self.target, self.program, args, timeout)
    }

    /// herdr's sessions; none if it doesn't answer.
    pub fn herdr_sessions(&self) -> Vec<HerdrSession> {
        self.run(&["session", "list", "--json"], COMMAND_TIMEOUT)
            .map(|out| herdr::parse_sessions(&out))
            .unwrap_or_default()
    }

    /// herdr's saved machines; none if it doesn't answer.
    pub fn herdr_machines(&self) -> Vec<Machine> {
        self.run(&["machine", "list", "--json"], COMMAND_TIMEOUT)
            .map(|out| herdr::parse_machines(&out))
            .unwrap_or_default()
    }

    /// The agents on the saved machine `machine_id`.
    pub fn herdr_machine_agents(&self, machine_id: &str) -> Vec<Agent> {
        self.run(&["--machine", machine_id, "agent", "list"], COMMAND_TIMEOUT)
            .map(|out| herdr::parse_agents(&out))
            .unwrap_or_default()
    }

    /// herdr's key bindings from its config file in the target, or the
    /// defaults.
    pub fn herdr_bindings(&self) -> Bindings {
        self.herdr_config()
            .map(|text| keys::herdr_bindings(&text))
            .unwrap_or_else(Bindings::herdr_defaults)
    }

    /// The text of herdr's config file in the target.
    fn herdr_config(&self) -> Option<String> {
        match self.target {
            Target::Local => {
                let path = if cfg!(windows) {
                    dirs::config_dir()?.join("herdr").join("config.toml")
                } else {
                    dirs::home_dir()?
                        .join(".config")
                        .join("herdr")
                        .join("config.toml")
                };
                std::fs::read_to_string(path).ok()
            }
            Target::Wsl(_) => self.runner.run(
                self.target,
                "sh",
                &["-c", r#"cat "$HOME/.config/herdr/config.toml""#],
                COMMAND_TIMEOUT,
            ),
        }
    }

    /// The workspace of the default session that works in `dir`: one with
    /// a pane there, otherwise one labeled `name`.
    pub fn herdr_workspace_for(&self, dir: &str, name: &str) -> Option<String> {
        let inside = |cwd: &str| {
            let dir = dir.trim_end_matches('/');
            cwd == dir
                || cwd
                    .strip_prefix(dir)
                    .is_some_and(|rest| rest.starts_with('/'))
        };
        if let Some(out) = self.run(&["pane", "list"], COMMAND_TIMEOUT)
            && let Some((id, _)) = herdr::parse_pane_workspaces(&out)
                .into_iter()
                .find(|(_, cwd)| inside(cwd))
        {
            return Some(id);
        }
        let out = self.run(&["workspace", "list"], COMMAND_TIMEOUT)?;
        herdr::parse_workspaces(&out)
            .into_iter()
            .find(|(_, label)| label == name)
            .map(|(id, _)| id)
    }

    pub fn herdr_focus_workspace(&self, id: &str) {
        self.run(&["workspace", "focus", id], COMMAND_TIMEOUT);
    }

    /// Create a workspace in `dir` labeled `label` and focus it; its id.
    pub fn herdr_create_workspace(&self, dir: &str, label: &str) -> Option<String> {
        let args = [
            "workspace",
            "create",
            "--cwd",
            dir,
            "--label",
            label,
            "--focus",
        ];
        let out = self.run(&args, COMMAND_TIMEOUT)?;
        herdr::parse_created_workspace(&out)
    }

    /// Focus the pane `pane_id` in herdr's `session`.
    pub fn herdr_focus_agent(&self, session: Option<&str>, pane_id: &str) {
        let mut args = session_args(session);
        args.extend(["agent", "focus", pane_id]);
        self.run(&args, COMMAND_TIMEOUT);
    }

    /// tmux's sessions; `None` without a server.
    pub fn tmux_sessions(&self) -> Option<Vec<TmuxSession>> {
        let out = self.run(&["list-sessions", "-F", tmux::LIST_FORMAT], COMMAND_TIMEOUT)?;
        Some(tmux::parse_sessions(&out))
    }

    /// tmux's prefix table; `None` unless tmux answers both questions.
    pub fn tmux_bindings(&self) -> Option<Bindings> {
        let prefix = self.run(&["show-options", "-gv", "prefix"], COMMAND_TIMEOUT)?;
        let list_keys = self.run(&["list-keys", "-T", "prefix"], COMMAND_TIMEOUT)?;
        Some(keys::tmux_bindings(prefix.trim(), &list_keys))
    }

    /// The working directory of `session`'s focused pane, a path in the
    /// target: of herdr's foreground process there, tmux's
    /// `pane_current_path`. Blocks for the client.
    pub fn focused_dir(&self, tool: Tool, session: Option<&str>) -> Option<String> {
        match tool {
            Tool::Herdr => {
                let mut args = session_args(session);
                args.extend(["pane", "list"]);
                let out = self.run(&args, DIR_TIMEOUT)?;
                herdr::parse_focused_dir(&out)
            }
            Tool::Tmux => {
                let mut args = vec!["display-message", "-p"];
                if let Some(session) = session {
                    args.extend(["-t", session]);
                }
                args.push("#{pane_current_path}");
                let out = self.run(&args, DIR_TIMEOUT)?;
                Some(out.trim().to_owned()).filter(|dir| !dir.is_empty())
            }
        }
    }
}

/// herdr's `--session` option for `session`; none for the default session.
fn session_args(session: Option<&str>) -> Vec<&str> {
    session.map_or_else(Vec::new, |session| vec!["--session", session])
}

/// The Git repository `dir` is in, in `target`.
pub fn git_toplevel(runner: &dyn Runner, target: &Target, dir: &str) -> Option<String> {
    runner
        .run(
            target,
            "git",
            &["-C", dir, "rev-parse", "--show-toplevel"],
            GIT_TIMEOUT,
        )
        .map(|out| out.trim().to_owned())
        .filter(|out| !out.is_empty())
}

/// The client of `tool` for `session`, program first: herdr starts or
/// attaches to it (`None`: the default session), tmux attaches to it
/// (`None`: the most recent one).
pub fn attach_argv(tool: Tool, program: &str, session: Option<&str>) -> Vec<String> {
    let mut argv = vec![program];
    match tool {
        Tool::Herdr => argv.extend(session_args(session)),
        Tool::Tmux => {
            argv.push("attach-session");
            if let Some(session) = session {
                argv.extend(["-t", session]);
            }
        }
    }
    owned(argv)
}

/// herdr as the client of the machine `machine_target`, in its session
/// `session` (the default one when empty or `"default"`).
pub fn herdr_remote_argv(program: &str, machine_target: &str, session: &str) -> Vec<String> {
    let mut argv = vec![program, "--remote", machine_target];
    if !session.is_empty() && session != "default" {
        argv.extend(["--session", session]);
    }
    owned(argv)
}

/// tmux creating the session `name`, or attaching to it if it exists,
/// started in `dir` when given.
pub fn tmux_session_argv(program: &str, name: &str, dir: Option<&str>) -> Vec<String> {
    let mut argv = vec![program, "new-session", "-A", "-s", name];
    if let Some(dir) = dir {
        argv.extend(["-c", dir]);
    }
    owned(argv)
}

fn owned(argv: Vec<&str>) -> Vec<String> {
    argv.into_iter().map(str::to_owned).collect()
}

/// Answers command lines from a script and records them.
#[cfg(test)]
pub(super) struct Scripted {
    answers: Vec<(Vec<String>, String)>,
    calls: std::sync::Mutex<Vec<(Vec<String>, Duration)>>,
}

#[cfg(test)]
impl Scripted {
    pub(super) fn new() -> Self {
        Self {
            answers: Vec::new(),
            calls: std::sync::Mutex::default(),
        }
    }

    /// Answer `argv` (program first) with `stdout`.
    pub(super) fn on(mut self, argv: &[&str], stdout: &str) -> Self {
        self.answers.push((owned(argv.to_vec()), stdout.to_owned()));
        self
    }

    /// The command lines run so far, program first, with their timeouts.
    pub(super) fn calls(&self) -> Vec<(Vec<String>, Duration)> {
        self.calls.lock().expect("not poisoned").clone()
    }
}

#[cfg(test)]
impl Runner for Scripted {
    fn run(
        &self,
        _target: &Target,
        program: &str,
        args: &[&str],
        timeout: Duration,
    ) -> Option<String> {
        let mut argv = vec![program.to_owned()];
        argv.extend(args.iter().map(|a| (*a).to_owned()));
        self.calls
            .lock()
            .expect("not poisoned")
            .push((argv.clone(), timeout));
        self.answers
            .iter()
            .find(|(wanted, _)| *wanted == argv)
            .map(|(_, out)| out.clone())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::wsl::Distro;

    fn wsl() -> Target {
        Target::Wsl(Distro {
            name: "d".into(),
            user: None,
        })
    }

    fn argvs(runner: &Scripted) -> Vec<Vec<String>> {
        runner.calls().into_iter().map(|(argv, _)| argv).collect()
    }

    const SESSIONS: &str = r#"{"sessions":[{"default":true,"name":"default","running":true,"session_dir":"/h","socket_path":"/h/herdr.sock"}]}"#;

    #[test]
    fn sessions_and_machines() {
        let target = wsl();
        let runner = Scripted::new()
            .on(&["herdr", "session", "list", "--json"], SESSIONS)
            .on(
                &["herdr", "machine", "list", "--json"],
                r#"[{"id": "m1", "label": "box", "target": "me@box", "session": "default", "enabled": true, "selected": false}]"#,
            );
        let client = Client::new(&runner, &target, "herdr");
        let sessions = client.herdr_sessions();
        assert_eq!(sessions.len(), 1);
        assert!(sessions[0].default && sessions[0].running);
        assert_eq!(runner.calls()[0].1, COMMAND_TIMEOUT);
        let machines = client.herdr_machines();
        assert_eq!(machines.len(), 1);
        assert_eq!(machines[0].target, "me@box");

        let silent = Scripted::new();
        let client = Client::new(&silent, &target, "herdr");
        assert!(client.herdr_sessions().is_empty());
        assert!(client.herdr_machines().is_empty());
    }

    #[test]
    fn machine_agents_use_the_machine_flag() {
        let target = wsl();
        let runner = Scripted::new().on(
            &["herdr", "--machine", "m1", "agent", "list"],
            r#"{"id":"cli:agent:list","result":{"agents":[{"agent":"omp","agent_status":"working","cwd":"/a","pane_id":"w1:p1","workspace_id":"w1"}]}}"#,
        );
        let agents = Client::new(&runner, &target, "herdr").herdr_machine_agents("m1");
        assert_eq!(agents.len(), 1);
        assert_eq!(agents[0].pane_id, "w1:p1");
    }

    #[test]
    fn workspace_for_prefers_pane_cwd_then_label() {
        let target = wsl();
        let panes = r#"{"id":"cli:pane:list","result":{"panes":[{"cwd":"/a/proj/sub","pane_id":"w1:p1","workspace_id":"w1"}]}}"#;
        let workspaces = r#"{"id":"cli:workspace:list","result":{"type":"workspace_list","workspaces":[{"label":"proj","workspace_id":"w2"},{"label":"other","workspace_id":"w3"}]}}"#;
        let runner = Scripted::new()
            .on(&["herdr", "pane", "list"], panes)
            .on(&["herdr", "workspace", "list"], workspaces);
        let client = Client::new(&runner, &target, "herdr");
        assert_eq!(
            client.herdr_workspace_for("/a/proj", "proj").as_deref(),
            Some("w1")
        );
        assert_eq!(
            argvs(&runner),
            [["herdr", "pane", "list"]],
            "no workspace list needed"
        );
        assert_eq!(
            client.herdr_workspace_for("/b/proj/", "proj").as_deref(),
            Some("w2"),
            "by label"
        );
        assert_eq!(
            client.herdr_workspace_for("/a/projx", "projx"),
            None,
            "/a/proj/sub isn't inside /a/projx"
        );
    }

    #[test]
    fn focus_and_create_workspace_argv() {
        let target = wsl();
        let created = r#"{"id":"cli:workspace:create","result":{"type":"workspace_created","workspace":{"workspace_id":"w10","label":"n"}}}"#;
        let runner = Scripted::new().on(
            &[
                "herdr",
                "workspace",
                "create",
                "--cwd",
                "/d",
                "--label",
                "n",
                "--focus",
            ],
            created,
        );
        let client = Client::new(&runner, &target, "herdr");
        client.herdr_focus_workspace("w1");
        assert_eq!(
            client.herdr_create_workspace("/d", "n").as_deref(),
            Some("w10")
        );
        assert_eq!(argvs(&runner)[0], ["herdr", "workspace", "focus", "w1"]);
    }

    #[test]
    fn focus_agent_puts_session_first() {
        let target = wsl();
        let runner = Scripted::new();
        let client = Client::new(&runner, &target, "herdr");
        client.herdr_focus_agent(Some("nv"), "w1:p1");
        client.herdr_focus_agent(None, "w1:p1");
        assert_eq!(
            argvs(&runner),
            [
                vec!["herdr", "--session", "nv", "agent", "focus", "w1:p1"],
                vec!["herdr", "agent", "focus", "w1:p1"],
            ]
        );
    }

    #[test]
    fn focused_dir_per_tool() {
        let target = wsl();
        let panes = r#"{"id":"cli:pane:list","result":{"panes":[{"cwd":"/b","foreground_cwd":"/b/y","focused":true,"pane_id":"w1:p1"}]}}"#;
        let runner = Scripted::new()
            .on(&["herdr", "--session", "nv", "pane", "list"], panes)
            .on(
                &[
                    "tmux",
                    "display-message",
                    "-p",
                    "-t",
                    "S",
                    "#{pane_current_path}",
                ],
                "/t\n",
            )
            .on(
                &["tmux", "display-message", "-p", "#{pane_current_path}"],
                " \n",
            );
        let herdr = Client::new(&runner, &target, "herdr");
        assert_eq!(
            herdr.focused_dir(Tool::Herdr, Some("nv")).as_deref(),
            Some("/b/y")
        );
        assert_eq!(runner.calls()[0].1, DIR_TIMEOUT);
        let tmux = Client::new(&runner, &target, "tmux");
        assert_eq!(
            tmux.focused_dir(Tool::Tmux, Some("S")).as_deref(),
            Some("/t")
        );
        assert_eq!(tmux.focused_dir(Tool::Tmux, None), None, "only whitespace");
    }

    #[test]
    fn tmux_sessions_and_bindings() {
        let target = wsl();
        let silent = Scripted::new();
        let client = Client::new(&silent, &target, "tmux");
        assert_eq!(client.tmux_sessions(), None, "no server");
        assert_eq!(client.tmux_bindings(), None);

        let listed = "main\t2\t1\t/home/me\n";
        let half = Scripted::new()
            .on(&["tmux", "list-sessions", "-F", tmux::LIST_FORMAT], listed)
            .on(&["tmux", "show-options", "-gv", "prefix"], "C-a\n");
        let client = Client::new(&half, &target, "tmux");
        let sessions = client.tmux_sessions().expect("a server");
        assert_eq!(sessions.len(), 1);
        assert_eq!(sessions[0].name, "main");
        assert_eq!(client.tmux_bindings(), None, "list-keys didn't answer");

        let both = half.on(
            &["tmux", "list-keys", "-T", "prefix"],
            "bind-key    -T prefix c       new-window\n",
        );
        let client = Client::new(&both, &target, "tmux");
        let bindings = client.tmux_bindings().expect("both answered");
        assert_ne!(bindings, Bindings::tmux_defaults());
    }

    #[test]
    fn herdr_bindings_over_wsl() {
        let target = wsl();
        let config = "[keys]\nprefix = \"ctrl+a\"\n";
        let runner = Scripted::new().on(
            &["sh", "-c", r#"cat "$HOME/.config/herdr/config.toml""#],
            config,
        );
        let bindings = Client::new(&runner, &target, "herdr").herdr_bindings();
        assert_eq!(bindings, keys::herdr_bindings(config));
        assert_ne!(bindings, Bindings::herdr_defaults());

        let silent = Scripted::new();
        assert_eq!(
            Client::new(&silent, &target, "herdr").herdr_bindings(),
            Bindings::herdr_defaults()
        );
    }

    #[test]
    fn git_toplevel_trims() {
        let target = wsl();
        let args = ["git", "-C", "/r/sub", "rev-parse", "--show-toplevel"];
        let runner = Scripted::new().on(&args, "/r\n");
        assert_eq!(
            git_toplevel(&runner, &target, "/r/sub").as_deref(),
            Some("/r")
        );
        assert_eq!(runner.calls()[0].1, GIT_TIMEOUT);
        let empty = Scripted::new().on(&args, "");
        assert_eq!(git_toplevel(&empty, &target, "/r/sub"), None);
    }

    #[test]
    fn launch_argv() {
        assert_eq!(attach_argv(Tool::Herdr, "herdr", None), ["herdr"]);
        assert_eq!(
            attach_argv(Tool::Herdr, "herdr", Some("nv")),
            ["herdr", "--session", "nv"]
        );
        assert_eq!(
            herdr_remote_argv("herdr", "me@host", "default"),
            ["herdr", "--remote", "me@host"]
        );
        assert_eq!(
            herdr_remote_argv("herdr", "me@host", ""),
            ["herdr", "--remote", "me@host"]
        );
        assert_eq!(
            herdr_remote_argv("herdr", "me@host", "work"),
            ["herdr", "--remote", "me@host", "--session", "work"]
        );
        assert_eq!(
            attach_argv(Tool::Tmux, "tmux", None),
            ["tmux", "attach-session"]
        );
        assert_eq!(
            attach_argv(Tool::Tmux, "tmux", Some("a")),
            ["tmux", "attach-session", "-t", "a"]
        );
        assert_eq!(
            tmux_session_argv("tmux", "main", None),
            ["tmux", "new-session", "-A", "-s", "main"]
        );
        assert_eq!(
            tmux_session_argv("tmux", "p", Some("/x")),
            ["tmux", "new-session", "-A", "-s", "p", "-c", "/x"]
        );
    }
}
