//! The background thread that asks herdr and tmux what runs: sessions,
//! saved machines, key bindings and the project of the focused pane. It
//! owns the agent monitors and stops, with them, when dropped.

use std::collections::HashMap;
use std::sync::mpsc::{self, RecvTimeoutError};
use std::time::{Duration, Instant};

use nuntio_config::Config;
use winit::event_loop::EventLoopProxy;

use super::agents::{Endpoint, Monitor, SessionKey};
use super::client::{Client, Process, git_toplevel};
use super::herdr::{Agent, HerdrSession, Machine};
use super::keys::Bindings;
use super::project::{TmuxProjectSession, project_name, tmux_project};
use super::resolve::resolve;
use super::tmux::TmuxSession;
use super::{Target, Tool};
use crate::event::UserEvent;
use crate::wsl::Distro;

/// How often the sessions are listed while nothing asks.
const POLL: Duration = Duration::from_secs(60);
/// How long the programs found stay valid.
const RESOLVE_AGE: Duration = Duration::from_secs(60);

/// What the service looks for; `None` turns a tool off.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MuxSettings {
    pub herdr: Option<String>,
    pub tmux: Option<String>,
}

impl MuxSettings {
    /// The settings `config` asks for; `None` when both tools are off.
    pub fn of(config: &Config) -> Option<Self> {
        let program = |tool: Tool| {
            let tool = tool.config(config);
            tool.enabled.then(|| tool.program.trim().to_owned())
        };
        let settings = Self {
            herdr: program(Tool::Herdr),
            tmux: program(Tool::Tmux),
        };
        (settings.herdr.is_some() || settings.tmux.is_some()).then_some(settings)
    }
}

/// A directory to find the project of.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ProjectDir {
    pub target: Target,
    pub dir: String,
}

/// A herdr workspace to focus or create, then attach to.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ProjectEntry {
    pub target: Target,
    pub program: String,
    pub dir: String,
    pub name: String,
    pub workspace: Option<String>,
}

/// An agent to focus in its herdr session.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AgentRef {
    pub key: SessionKey,
    pub program: String,
    pub pane_id: String,
}

#[derive(Debug)]
pub enum Request {
    /// List again; with a project dir (the shell menu opened), also find
    /// its project and ask the saved machines for their agents.
    Refresh {
        project: Option<ProjectDir>,
    },
    OpenProject(ProjectEntry),
    FocusAgent(AgentRef),
}

/// A client to open in a new tab, or the tab to switch to.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MuxOpen {
    pub tool: Tool,
    pub target: Target,
    pub session: Option<String>,
    pub argv: Vec<String>,
    pub dir: Option<String>,
}

/// What the service found, for the shell menu and forwarding.
#[derive(Debug, Clone, Default)]
pub struct MuxSnapshot {
    pub targets: Vec<TargetState>,
    pub project: Option<Project>,
}

impl MuxSnapshot {
    pub fn target(&self, target: &Target) -> Option<&TargetState> {
        self.targets.iter().find(|t| &t.target == target)
    }

    /// The key bindings of `tool` in `target`, its defaults until they are
    /// known.
    pub fn bindings(&self, tool: Tool, target: &Target) -> Bindings {
        let state = self.target(target);
        let found = match tool {
            Tool::Herdr => state.and_then(|s| s.herdr.as_ref()).map(|h| &h.bindings),
            Tool::Tmux => state.and_then(|s| s.tmux.as_ref()).map(|t| &t.bindings),
        };
        match (found, tool) {
            (Some(bindings), _) => bindings.clone(),
            (None, Tool::Herdr) => Bindings::herdr_defaults(),
            (None, Tool::Tmux) => Bindings::tmux_defaults(),
        }
    }

    /// The program found for `tool` in `target`.
    pub fn program(&self, tool: Tool, target: &Target) -> Option<&str> {
        let state = self.target(target)?;
        match tool {
            Tool::Herdr => state.herdr.as_ref().map(|h| h.program.as_str()),
            Tool::Tmux => state.tmux.as_ref().map(|t| t.program.as_str()),
        }
    }
}

#[derive(Debug, Clone)]
pub struct TargetState {
    pub target: Target,
    pub herdr: Option<HerdrState>,
    pub tmux: Option<TmuxState>,
}

#[derive(Debug, Clone)]
pub struct HerdrState {
    pub program: String,
    pub sessions: Vec<HerdrSession>,
    pub machines: Vec<Machine>,
    /// The agents of each saved machine, by machine id.
    pub machine_agents: HashMap<String, Vec<Agent>>,
    pub bindings: Bindings,
}

#[derive(Debug, Clone)]
pub struct TmuxState {
    pub program: String,
    pub sessions: Vec<TmuxSession>,
    pub bindings: Bindings,
}

/// The project of the focused pane: its Git repository, or its directory.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Project {
    pub target: Target,
    pub dir: String,
    pub name: String,
    /// The herdr workspace already open there.
    pub herdr_workspace: Option<String>,
    /// The tmux session for it, if tmux is on.
    pub tmux_session: Option<TmuxProjectSession>,
}

/// The service thread; it stops, with the agent monitors, when dropped.
pub struct MuxService {
    settings: MuxSettings,
    requests: mpsc::Sender<Request>,
}

impl MuxService {
    pub fn start(settings: MuxSettings, proxy: EventLoopProxy<UserEvent>) -> Self {
        let (requests, received) = mpsc::channel();
        let worker_settings = settings.clone();
        std::thread::Builder::new()
            .name("multiplexers".into())
            .spawn(move || Worker::new(worker_settings, proxy).serve(&received))
            .expect("spawning a thread");
        Self { settings, requests }
    }

    pub fn settings(&self) -> &MuxSettings {
        &self.settings
    }

    pub fn send(&self, request: Request) {
        let _ = self.requests.send(request);
    }
}

struct Worker {
    settings: MuxSettings,
    proxy: EventLoopProxy<UserEvent>,
    targets: Vec<Target>,
    programs: HashMap<Target, (Instant, HashMap<Tool, String>)>,
    snapshot: MuxSnapshot,
    monitors: HashMap<SessionKey, Monitor>,
}

impl Worker {
    fn new(settings: MuxSettings, proxy: EventLoopProxy<UserEvent>) -> Self {
        let mut targets = vec![Target::Local];
        targets.extend(
            nuntio_config::detect::wsl_distributions()
                .into_iter()
                .map(|d| {
                    Target::Wsl(Distro {
                        name: d.value,
                        user: None,
                    })
                }),
        );
        Self {
            settings,
            proxy,
            targets,
            programs: HashMap::new(),
            snapshot: MuxSnapshot::default(),
            monitors: HashMap::new(),
        }
    }

    fn serve(mut self, requests: &mpsc::Receiver<Request>) {
        self.refresh(None);
        loop {
            match requests.recv_timeout(POLL) {
                Ok(Request::Refresh { mut project }) => {
                    // Menus opened in a row: only the last one matters.
                    while let Ok(next) = requests.try_recv() {
                        match next {
                            Request::Refresh { project: p } => project = p,
                            other => self.handle(other),
                        }
                    }
                    self.refresh(project);
                }
                Ok(other) => self.handle(other),
                Err(RecvTimeoutError::Timeout) => self.refresh(None),
                Err(RecvTimeoutError::Disconnected) => return,
            }
        }
    }

    fn handle(&mut self, request: Request) {
        match request {
            Request::Refresh { project } => self.refresh(project),
            Request::OpenProject(entry) => self.open_project(entry),
            Request::FocusAgent(agent) => {
                Client::new(&Process, &agent.key.target, &agent.program)
                    .herdr_focus_agent(agent.key.session.as_deref(), &agent.pane_id);
            }
        }
    }

    /// The programs `target` has, found again once they are old.
    fn programs(&mut self, target: &Target) -> HashMap<Tool, String> {
        if let Some((found, programs)) = self.programs.get(target)
            && found.elapsed() < RESOLVE_AGE
        {
            return programs.clone();
        }
        let mut tools = Vec::new();
        if let Some(program) = &self.settings.herdr {
            tools.push((Tool::Herdr, program.as_str()));
        }
        if let Some(program) = &self.settings.tmux {
            tools.push((Tool::Tmux, program.as_str()));
        }
        let programs = resolve(target, &tools);
        tracing::debug!(?target, ?programs, "multiplexers found");
        self.programs
            .insert(target.clone(), (Instant::now(), programs.clone()));
        programs
    }

    fn refresh(&mut self, project: Option<ProjectDir>) {
        let menu = project.is_some();
        let mut targets = Vec::new();
        for target in self.targets.clone() {
            let programs = self.programs(&target);
            let previous = self.snapshot.target(&target);
            let herdr = programs.get(&Tool::Herdr).map(|program| {
                herdr_state(
                    &Client::new(&Process, &target, program),
                    menu,
                    previous.and_then(|p| p.herdr.as_ref()),
                )
            });
            let tmux = programs.get(&Tool::Tmux).map(|program| {
                tmux_state(
                    &Client::new(&Process, &target, program),
                    previous.and_then(|p| p.tmux.as_ref()),
                )
            });
            if herdr.is_some() || tmux.is_some() {
                targets.push(TargetState {
                    target,
                    herdr,
                    tmux,
                });
            }
        }
        self.snapshot.targets = targets;
        if let Some(dir) = project {
            self.snapshot.project = Some(self.project(&dir));
        }
        let _ = self
            .proxy
            .send_event(UserEvent::Mux(Box::new(self.snapshot.clone())));
        self.sync_monitors();
    }

    fn project(&self, wanted: &ProjectDir) -> Project {
        let target = &wanted.target;
        let dir = git_toplevel(&Process, target, &wanted.dir).unwrap_or_else(|| wanted.dir.clone());
        let name = project_name(&dir);
        let state = self.snapshot.target(target);
        let herdr_workspace = state
            .and_then(|s| s.herdr.as_ref())
            .filter(|h| h.sessions.iter().any(|s| s.default && s.running))
            .and_then(|h| {
                Client::new(&Process, target, &h.program).herdr_workspace_for(&dir, &name)
            });
        let tmux_session = state
            .and_then(|s| s.tmux.as_ref())
            .map(|t| tmux_project(&t.sessions, &dir));
        Project {
            target: target.clone(),
            dir,
            name,
            herdr_workspace,
            tmux_session,
        }
    }

    fn open_project(&mut self, entry: ProjectEntry) {
        let client = Client::new(&Process, &entry.target, &entry.program);
        match &entry.workspace {
            Some(id) => client.herdr_focus_workspace(id),
            None => {
                let created = client.herdr_create_workspace(&entry.dir, &entry.name);
                tracing::debug!(workspace = ?created, "created herdr workspace");
            }
        }
        let _ = self.proxy.send_event(UserEvent::MuxOpen(MuxOpen {
            tool: Tool::Herdr,
            target: entry.target,
            session: None,
            argv: vec![entry.program],
            dir: Some(entry.dir),
        }));
    }

    /// One monitor per running herdr session, while herdr is on.
    fn sync_monitors(&mut self) {
        if self.settings.herdr.is_none() {
            self.monitors.clear();
            return;
        }
        let mut running = Vec::new();
        for state in &self.snapshot.targets {
            let Some(herdr) = &state.herdr else { continue };
            for session in herdr.sessions.iter().filter(|s| s.running) {
                let key = SessionKey {
                    target: state.target.clone(),
                    session: (!session.default).then(|| session.name.clone()),
                };
                running.push((key, Endpoint::of(&state.target, &session.socket)));
            }
        }
        self.monitors
            .retain(|key, monitor| monitor.alive() && running.iter().any(|(k, _)| k == key));
        for (key, endpoint) in running {
            if !self.monitors.contains_key(&key) {
                let monitor = Monitor::start(key.clone(), endpoint, self.proxy.clone());
                self.monitors.insert(key, monitor);
            }
        }
    }
}

fn herdr_state(client: &Client, menu: bool, previous: Option<&HerdrState>) -> HerdrState {
    let sessions = client.herdr_sessions();
    let machines = if *client.target() == Target::Local {
        client.herdr_machines()
    } else {
        Vec::new()
    };
    let machine_agents = if menu {
        machine_agents(client, &machines)
    } else {
        previous
            .map(|p| p.machine_agents.clone())
            .unwrap_or_default()
    };
    HerdrState {
        program: client.program().to_owned(),
        sessions,
        machines,
        machine_agents,
        bindings: client.herdr_bindings(),
    }
}

/// The agents of each saved machine, asked in parallel.
fn machine_agents(client: &Client, machines: &[Machine]) -> HashMap<String, Vec<Agent>> {
    std::thread::scope(|scope| {
        let asks: Vec<_> = machines
            .iter()
            .map(|machine| {
                scope.spawn(move || {
                    let agents = client.herdr_machine_agents(&machine.id);
                    (machine.id.clone(), agents)
                })
            })
            .collect();
        asks.into_iter().filter_map(|a| a.join().ok()).collect()
    })
}

fn tmux_state(client: &Client, previous: Option<&TmuxState>) -> TmuxState {
    let program = client.program().to_owned();
    let Some(sessions) = client.tmux_sessions() else {
        // No server: no sessions, and nothing to forward keys to.
        return TmuxState {
            program,
            sessions: Vec::new(),
            bindings: previous
                .map(|p| p.bindings.clone())
                .unwrap_or_else(Bindings::tmux_defaults),
        };
    };
    TmuxState {
        program,
        sessions,
        bindings: client
            .tmux_bindings()
            .unwrap_or_else(Bindings::tmux_defaults),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::mux::client::Scripted;
    use crate::mux::keys;

    #[test]
    fn tmux_state_without_server_keeps_previous_bindings() {
        let target = Target::Wsl(Distro {
            name: "d".into(),
            user: None,
        });
        let custom = keys::tmux_bindings("C-a", "bind-key    -T prefix c       new-window\n");
        let previous = TmuxState {
            program: "tmux".into(),
            sessions: Vec::new(),
            bindings: custom.clone(),
        };
        let silent = Scripted::new();
        let state = tmux_state(&Client::new(&silent, &target, "tmux"), Some(&previous));
        assert!(state.sessions.is_empty());
        assert_eq!(state.bindings, custom, "the server may only be stopped");
        let state = tmux_state(&Client::new(&silent, &target, "tmux"), None);
        assert_eq!(state.bindings, Bindings::tmux_defaults());
    }
}
