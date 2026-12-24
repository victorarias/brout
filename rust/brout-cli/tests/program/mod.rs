//! Runs the brout program itself, as a person or launchd does.

#![allow(dead_code)] // each test program uses a part of it

use std::path::{Path, PathBuf};
use std::process::{Child, Command, Output, Stdio};

use std::io::{BufRead, BufReader, Read};

/// A directory with the config of one test in it.
pub struct Home {
    pub dir: tempfile::TempDir,
}

impl Home {
    pub fn new() -> Home {
        Home { dir: tempfile::tempdir().unwrap() }
    }

    pub fn path(&self, name: &str) -> PathBuf {
        self.dir.path().join(name)
    }

    /// Writes a config and returns its path.
    pub fn config(&self, name: &str, text: &str) -> String {
        std::fs::write(self.path(name), text).unwrap();
        self.path(name).to_str().unwrap().into()
    }
}

/// brout with args, and with no config or proxy of the machine it runs on.
pub fn command(args: &[&str]) -> Command {
    let mut command = Command::new(env!("CARGO_BIN_EXE_brout"));
    command.args(args).env("HOME", "/nonexistent").env_remove("XDG_CONFIG_HOME").env_remove("XDG_STATE_HOME");
    command
}

/// What a run of brout printed, and whether it succeeded.
#[derive(Debug)]
pub struct Ran {
    pub ok: bool,
    pub stdout: String,
    pub stderr: String,
}

impl From<Output> for Ran {
    fn from(out: Output) -> Ran {
        let text = |bytes| String::from_utf8(bytes).unwrap();
        Ran { ok: out.status.success(), stdout: text(out.stdout), stderr: text(out.stderr) }
    }
}

/// Runs brout to its end.
pub fn brout(args: &[&str]) -> Ran {
    command(args).output().unwrap().into()
}

/// A running brout serve.
pub struct Serve {
    child: Child,
    pub address: String,
}

/// Starts brout serve with the config at path, and waits until it listens.
pub fn serve(config: &str, env: &[(&str, &str)]) -> Serve {
    serve_with(config, env, Stdio::piped())
}

/// As serve, with stderr going to stderr.
pub fn serve_with(config: &str, env: &[(&str, &str)], stderr: Stdio) -> Serve {
    let mut child = command(&["serve", "--config", config]).envs(env.iter().copied()).stdout(Stdio::piped()).stderr(stderr).spawn().unwrap();
    let mut line = String::new();
    BufReader::new(child.stdout.as_mut().unwrap()).read_line(&mut line).unwrap();
    let Some(address) = line.trim().strip_prefix("brout listening on http://") else {
        let ended = child.wait_with_output().unwrap();
        panic!("serve printed {line:?} and {}", String::from_utf8_lossy(&ended.stderr));
    };
    Serve { address: address.into(), child }
}

impl Serve {
    /// Asks it to stop, as launchd does, and returns once it has.
    pub fn terminate(&self) {
        let pid = self.child.id().to_string();
        assert!(Command::new("kill").args(["-TERM", &pid]).status().unwrap().success());
    }

    /// Stops it and checks that it ended well. It returns what it wrote to stderr.
    pub fn stop(mut self) -> String {
        self.terminate();
        self.wait()
    }

    pub fn wait(&mut self) -> String {
        let mut stderr = String::new();
        if let Some(mut out) = self.child.stderr.take() {
            out.read_to_string(&mut stderr).unwrap();
        }
        assert!(self.child.wait().unwrap().success(), "serve failed after shutdown: {stderr}");
        stderr
    }
}

impl Drop for Serve {
    fn drop(&mut self) {
        // It ended already, unless the test failed.
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

pub fn exists(path: impl AsRef<Path>) -> bool {
    path.as_ref().exists()
}
