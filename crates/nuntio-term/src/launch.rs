//! Starting a pane's program: its environment, the macOS login, and the
//! transport it runs on (a PTY, or on Windows nuntio-wsl's pipes with a
//! ConPTY fallback).

use std::collections::HashMap;
#[cfg(target_os = "macos")]
use std::path::Path;
use std::path::PathBuf;
use std::sync::{Arc, Mutex};

use alacritty_terminal::event::WindowSize;
use alacritty_terminal::tty;

use crate::backend::{Backend, Capabilities, Fallback};
use crate::pane::{Program, Remote, Shell, SpawnError, Transport};
#[cfg(windows)]
use crate::wsl_pipe::WslPipe;

/// What to start, and how it is connected.
pub(crate) struct Launch {
    pub program: Program,
    pub working_directory: Option<PathBuf>,
    /// More environment variables; they replace inherited ones and ours.
    pub env: Vec<(String, String)>,
    /// The X11 window id, for `$WINDOWID`.
    pub window_id: Option<u64>,
    pub transport: Transport,
}

/// A started program.
pub(crate) struct Launched {
    pub backend: Backend,
    /// For a WSL pane: the same shell through ConPTY, if nuntio-wsl fails.
    pub fallback: Option<Fallback>,
    /// A one-off command, not a shell.
    pub runs_command: bool,
    /// The backend's process is `login`; the shell is its child.
    #[cfg(target_os = "macos")]
    pub via_login: bool,
}

/// Start `launch` at `size`. `remote` receives what nuntio-wsl reports about
/// a WSL pane; it stays empty for every other transport.
pub(crate) fn launch(
    launch: Launch,
    size: WindowSize,
    #[cfg_attr(
        not(windows),
        expect(unused_variables, reason = "only nuntio-wsl reports")
    )]
    remote: Arc<Mutex<Remote>>,
) -> Result<Launched, SpawnError> {
    let Launch {
        program,
        working_directory,
        env: extra_env,
        window_id,
        transport,
    } = launch;
    let capabilities = match transport {
        Transport::Pty => Capabilities::PTY,
        Transport::WslHelper { .. } => Capabilities::WSL,
    };
    let mut env = HashMap::from([
        ("TERM".into(), "xterm-256color".into()),
        ("COLORTERM".into(), "truecolor".into()),
        ("TERM_PROGRAM".into(), "nuntio".into()),
        (
            "TERM_PROGRAM_VERSION".into(),
            env!("CARGO_PKG_VERSION").into(),
        ),
    ]);
    // omp/pi pick an image protocol only from variables of terminals they
    // know. Kitty rather than iTerm2: herdr passes only Kitty graphics on
    // to its outer terminal, and a herdr server started in a nuntio pane
    // hands this variable to every pane of its own. Not where the stream is
    // rewritten: the ConPTY built into Windows passes image sequences ahead
    // of the cursor moves before them, so omp stays with its text fallback
    // there. Empty rather than absent, so a value inherited from a nuntio
    // pane doesn't win.
    env.insert(
        "PI_FORCE_IMAGE_PROTOCOL".into(),
        if capabilities.rewrites_stream {
            ""
        } else {
            "kitty"
        }
        .into(),
    );
    // alacritty sets both to the window id it is given and offers no way to
    // unset them; `Options::env` is applied last, so empty values win. Empty
    // is the closest to unset: `[ -n "$WINDOWID" ]` behaves as if it were.
    #[cfg(unix)]
    env.extend([
        (
            "WINDOWID".into(),
            window_id.map(|id| id.to_string()).unwrap_or_default(),
        ),
        ("ALACRITTY_WINDOW_ID".into(), String::new()),
    ]);
    env.extend(extra_env);
    #[cfg(windows)]
    env.insert(
        "WSLENV".into(),
        wslenv(std::env::var("WSLENV").ok().as_deref()),
    );
    let runs_command = matches!(program, Program::Command(_));
    // Without a shell, alacritty runs the default one through `login`
    // on macOS as well.
    #[cfg(target_os = "macos")]
    let (shell, via_login) = match program {
        Program::Default => (None, true),
        Program::Command(shell) => (Some(shell), false),
        Program::Login(shell) => {
            let user = std::env::var("USER").unwrap_or_default();
            // `login` looks for `.hushlogin` in the current directory only.
            let hush = std::env::var_os("HOME")
                .is_some_and(|home| Path::new(&home).join(".hushlogin").exists());
            match login_command(&shell, &user, hush) {
                Some(login) => (Some(login), true),
                None => {
                    tracing::debug!("USER is not set, starting the shell without login");
                    (Some(shell), false)
                }
            }
        }
    };
    #[cfg(not(target_os = "macos"))]
    let shell = match program {
        Program::Default => None,
        Program::Command(shell) | Program::Login(shell) => Some(shell),
    };
    let (backend, fallback) = match transport {
        Transport::Pty => {
            let options = tty_options(shell, working_directory, env);
            let pty = tty::new(&options, size, window_id.unwrap_or(0)).map_err(SpawnError::Pty)?;
            (Backend::Pty(pty), None)
        }
        #[cfg(windows)]
        Transport::WslHelper { fallback: conpty } => {
            let helper = shell.unwrap_or_default();
            let mut helper_env = env.clone();
            // wsl.exe writes its own messages in UTF-8 instead of UTF-16.
            helper_env.insert("WSL_UTF8".into(), "1".into());
            let pipe = WslPipe::spawn(&helper.program, &helper.args, &helper_env, size, remote)
                .map_err(SpawnError::Pty)?;
            // ConPTY rewrites the stream (see above).
            let mut env = env;
            env.insert("PI_FORCE_IMAGE_PROTOCOL".into(), String::new());
            let options = tty_options(Some(conpty), working_directory, env);
            let fallback: Fallback =
                Box::new(move |size| tty::new(&options, size, 0).map(Backend::Pty));
            (Backend::Wsl(pipe), Some(fallback))
        }
        #[cfg(not(windows))]
        Transport::WslHelper { .. } => {
            return Err(SpawnError::Pty(std::io::Error::new(
                std::io::ErrorKind::Unsupported,
                "WSL panes exist only on Windows",
            )));
        }
    };
    Ok(Launched {
        backend,
        fallback,
        runs_command,
        #[cfg(target_os = "macos")]
        via_login,
    })
}

/// Run `shell` as a login shell the way alacritty runs the default one:
/// through `login -flp`, which registers the session, with `exec -a` giving
/// the shell a `-` in front of its name (`-l` keeps `login` from doing
/// that, and from changing to the home directory).
#[cfg(any(target_os = "macos", test))]
fn login_command(shell: &Shell, user: &str, hush: bool) -> Option<Shell> {
    if user.is_empty() {
        return None;
    }
    let flags = if hush { "-qflp" } else { "-flp" };
    Some(Shell {
        program: "/usr/bin/login".into(),
        args: vec![
            flags.into(),
            user.into(),
            "/bin/zsh".into(),
            "-fc".into(),
            exec_as_login(shell),
        ],
    })
}

/// The zsh command that starts `shell` with `-<name>` as `argv[0]`.
#[cfg(any(target_os = "macos", test))]
fn exec_as_login(shell: &Shell) -> String {
    let name = std::path::Path::new(&shell.program)
        .file_name()
        .map_or(shell.program.clone(), |n| n.to_string_lossy().into_owned());
    let mut command = format!(
        "exec -a {} {}",
        sh_quote(&format!("-{name}")),
        sh_quote(&shell.program)
    );
    for arg in &shell.args {
        command.push(' ');
        command.push_str(&sh_quote(arg));
    }
    command
}

/// `s` as one single-quoted shell word.
#[cfg(any(target_os = "macos", test))]
fn sh_quote(s: &str) -> String {
    format!("'{}'", s.replace('\'', "'\\''"))
}

/// alacritty's options for a pseudoterminal running `shell`.
fn tty_options(
    shell: Option<Shell>,
    working_directory: Option<PathBuf>,
    env: HashMap<String, String>,
) -> tty::Options {
    tty::Options {
        shell: shell.map(|s| tty::Shell::new(s.program, s.args)),
        working_directory,
        drain_on_exit: true,
        env,
        #[cfg(windows)]
        escape_args: true,
    }
}

/// `WSLENV` that also passes our terminal variables into WSL, keeping
/// entries the user already has.
#[cfg(any(windows, test))]
fn wslenv(existing: Option<&str>) -> String {
    let mut entries: Vec<&str> = existing
        .unwrap_or_default()
        .split(':')
        .filter(|e| !e.is_empty())
        .collect();
    for var in [
        "TERM",
        "COLORTERM",
        "TERM_PROGRAM",
        "TERM_PROGRAM_VERSION",
        "PI_FORCE_IMAGE_PROTOCOL",
    ] {
        // Entries may carry flags, like `TERM/u`.
        if !entries.iter().any(|e| e.split('/').next() == Some(var)) {
            entries.push(var);
        }
    }
    entries.join(":")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn wslenv_keeps_user_entries() {
        let all = "TERM:COLORTERM:TERM_PROGRAM:TERM_PROGRAM_VERSION:PI_FORCE_IMAGE_PROTOCOL";
        assert_eq!(wslenv(None), all);
        assert_eq!(wslenv(Some("")), all);
        assert_eq!(wslenv(Some("GOPATH/l")), format!("GOPATH/l:{all}"));
        assert_eq!(
            wslenv(Some("TERM/u:FOO")),
            "TERM/u:FOO:COLORTERM:TERM_PROGRAM:TERM_PROGRAM_VERSION:PI_FORCE_IMAGE_PROTOCOL"
        );
    }

    #[test]
    fn login_shells_keep_their_arguments_quoted() {
        let shell = Shell {
            program: "/opt/homebrew/bin/fish".into(),
            args: vec!["--init-command".into(), "echo 'hi' $HOME".into()],
        };
        assert_eq!(
            exec_as_login(&shell),
            r#"exec -a '-fish' '/opt/homebrew/bin/fish' '--init-command' 'echo '\''hi'\'' $HOME'"#
        );
    }

    #[test]
    fn login_is_only_used_with_a_user() {
        let zsh = Shell {
            program: "/bin/zsh".into(),
            args: vec![],
        };
        assert!(login_command(&zsh, "", false).is_none());
        let l = login_command(&zsh, "felix", false).unwrap();
        assert_eq!(l.program, "/usr/bin/login");
        assert_eq!(
            l.args,
            [
                "-flp",
                "felix",
                "/bin/zsh",
                "-fc",
                "exec -a '-zsh' '/bin/zsh'"
            ]
        );
        assert_eq!(login_command(&zsh, "felix", true).unwrap().args[0], "-qflp");
    }
}
