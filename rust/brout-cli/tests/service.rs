//! cmd/brout/service_test.go, converted: it runs the program.

mod program;

#[cfg(not(target_os = "macos"))]
#[test]
fn needs_macos() {
    for command in ["install", "uninstall", "status"] {
        let ran = program::brout(&["service", command]);
        assert!(!ran.ok && ran.stderr.contains("requires macOS"), "{ran:?}");
    }
}

#[cfg(target_os = "macos")]
mod macos {
    use std::os::unix::fs::PermissionsExt;
    use std::path::{Path, PathBuf};
    use std::process::Command;

    use serde_json::{Value, json};

    use super::program::{Home, Ran, command, exists};

    /// launchctl is the external service boundary. The fake records registration
    /// and validates the real plist with macOS's plutil, without touching launchd.
    const FAKE_LAUNCHCTL: &str = r#"#!/bin/sh
set -eu
printf '%s\n' "$*" >> "$BROUT_TEST_LAUNCHCTL/calls"
case "$1" in
  print)
    if [ "${BROUT_TEST_PRINT_FAIL:-}" = yes ]; then echo 'permission denied' >&2; exit 1; fi
    if [ -f "$BROUT_TEST_LAUNCHCTL/loaded" ]; then printf '%s\n' "${BROUT_TEST_STATUS:-}"; exit 0; fi
    echo 'Could not find service' >&2
    exit 113
    ;;
  bootstrap)
    if [ "${BROUT_TEST_BOOTSTRAP_FAIL:-}" = yes ]; then echo 'bootstrap failed' >&2; exit 1; fi
    /usr/bin/plutil -lint "$3"
    /bin/cp "$3" "$BROUT_TEST_LAUNCHCTL/agent.plist"
    /usr/bin/touch "$BROUT_TEST_LAUNCHCTL/loaded"
    ;;
  bootout)
    if [ "${BROUT_TEST_BOOTOUT_FAIL:-}" = yes ]; then echo 'bootout failed' >&2; exit 1; fi
    test "$2" = --wait
    /bin/rm "$BROUT_TEST_LAUNCHCTL/loaded"
    ;;
  *) exit 1 ;;
esac
"#;

    /// An account of its own, with a fake launchctl.
    struct Account {
        files: Home,
        home: PathBuf,
        bin: PathBuf,
        env: Vec<(&'static str, String)>,
    }

    impl Account {
        fn new() -> Account {
            let files = Home::new();
            let (home, bin) = (files.path("home & spaces"), files.path("bin"));
            std::fs::create_dir(&home).unwrap();
            std::fs::create_dir(&bin).unwrap();
            std::fs::write(bin.join("launchctl"), FAKE_LAUNCHCTL).unwrap();
            mode(&bin.join("launchctl"), 0o700);
            Account { files, home, bin, env: Vec::new() }
        }

        fn state(&self) -> PathBuf {
            self.home.join("state & spaces")
        }

        fn plist(&self) -> PathBuf {
            self.home.join("Library/LaunchAgents/io.github.victorarias.brout.plist")
        }

        fn set(&mut self, name: &'static str, value: &str) {
            self.env.push((name, value.into()));
        }

        fn with(&self, mut command: Command) -> Command {
            let path = format!("{}:{}", self.bin.display(), std::env::var("PATH").unwrap());
            command.env("HOME", &self.home).env("XDG_STATE_HOME", self.state()).env("BROUT_TEST_LAUNCHCTL", &self.bin).env("PATH", path);
            command.envs(self.env.iter().map(|(name, value)| (name, value)));
            command
        }

        /// Runs brout service with args.
        fn service(&self, args: &[&str]) -> Ran {
            self.with(command(&[&["service"], args].concat())).output().unwrap().into()
        }
    }

    fn mode(path: &Path, mode: u32) {
        std::fs::set_permissions(path, PermissionsExt::from_mode(mode)).unwrap();
    }

    #[test]
    fn lifecycle() {
        let mut a = Account::new();
        let path = a.files.config("config.toml", "listen = \"127.0.0.1:18979\"\nrouting = [\"typesafe/jev-latest\"]\n[providers.typesafe]\napi_key = \"must-not-appear-in-plist\"\n");
        let not_loaded = |ran: Ran| assert_eq!((ran.ok, ran.stdout.as_str()), (true, "not loaded\n"));
        not_loaded(a.service(&["status"]));

        // Installation and status must retain a custom path even from another
        // working directory.
        let dir = a.files.dir.path().canonicalize().unwrap();
        let path = dir.join(Path::new(&path).file_name().unwrap());
        let ran: Ran = a.with(command(&["service", "install", "--config", "config.toml"])).current_dir(&dir).output().unwrap().into();
        assert!(ran.ok && ran.stdout.contains("http://127.0.0.1:18979"), "{ran:?}");
        let body = Command::new("/usr/bin/plutil").args(["-convert", "json", "-o", "-"]).arg(a.plist()).output().unwrap().stdout;
        assert!(!String::from_utf8_lossy(&body).contains("must-not-appear-in-plist"));
        let agent: Value = serde_json::from_slice(&body).unwrap();
        let args = agent["ProgramArguments"].as_array().unwrap();
        assert!(Path::new(args[0].as_str().unwrap()).is_absolute());
        assert_eq!(args[1..], [json!("serve"), json!("--config"), json!(path)]);
        assert_eq!((&agent["RunAtLoad"], &agent["KeepAlive"]), (&json!(true), &json!(true)));
        assert_eq!(agent["EnvironmentVariables"], json!({"HOME": a.home, "XDG_STATE_HOME": a.state()}));
        for log in ["StandardOutPath", "StandardErrorPath"] {
            assert_eq!(Path::new(agent[log].as_str().unwrap()).parent(), Some(&*a.state().join("brout")));
        }

        // A second HOME shares launchd, so it must not replace a loaded agent.
        let other = a.files.path("other");
        std::fs::create_dir(&other).unwrap();
        let ran: Ran = a.with(command(&["service", "install", "--config"])).arg(&path).env("HOME", &other).output().unwrap().into();
        assert!(!ran.ok && ran.stderr.contains("already loaded"), "{ran:?}");
        assert!(!exists(other.join("Library")));

        let ran = a.service(&["status"]);
        assert!(ran.ok && ran.stdout.contains("http://127.0.0.1:18979") && ran.stdout.contains(path.to_str().unwrap()), "{ran:?}");
        a.set("BROUT_TEST_BOOTOUT_FAIL", "yes");
        assert!(!a.service(&["uninstall"]).ok, "uninstall hid bootout failure");
        assert!(exists(a.plist()), "failed bootout lost plist");
        a.set("BROUT_TEST_BOOTOUT_FAIL", "");
        assert!(a.service(&["uninstall"]).ok);
        assert!(!exists(a.plist()));
        not_loaded(a.service(&["status"]));
        assert!(a.service(&["uninstall"]).ok, "repeat uninstall");
    }

    #[test]
    fn install_rejects_shell_keys() {
        for (config, want) in [
            (
                "[providers.typesafe]\napi_key_env = \"BROUT_TEST_KEY\"\n",
                "providers.typesafe.api_key_env names BROUT_TEST_KEY; launchd does not inherit your shell environment; put the key in the config as api_key",
            ),
            (
                "[providers.gateway]\nprotocol = \"openai\"\nheaders_env = { x-api-key = \"BROUT_TEST_KEY\" }\n",
                r#"providers.gateway.headers_env."x-api-key" names BROUT_TEST_KEY; launchd does not inherit your shell environment; put the value in the config under headers"#,
            ),
        ] {
            let mut a = Account::new();
            a.set("BROUT_TEST_KEY", "available-in-this-shell");
            let ran = a.service(&["install", "--config", &a.files.config("config.toml", config)]);
            assert!(!ran.ok && ran.stderr.contains(want), "{ran:?}");
            assert!(!exists(a.bin.join("calls")), "invalid config reached launchctl");
        }
    }

    #[test]
    fn launchctl_errors_are_visible() {
        let mut a = Account::new();
        a.set("BROUT_TEST_PRINT_FAIL", "yes");
        let ran = a.service(&["status"]);
        assert!(!ran.ok && ran.stderr.contains("exit status 1: permission denied"), "{ran:?}");
    }

    #[test]
    fn status_diagnostics() {
        let mut a = Account::new();
        let path = a.files.config("config.toml", "listen = \"127.0.0.1:18979\"\n");
        assert!(a.service(&["install", "--config", &path]).ok);
        let cases: [(&str, &[&str]); 4] = [
            (
                "gui/501/brout = {\n\tstate = running\n\tpid = 12345\n\tlast exit code = (never exited)\n\tresource coalition = {\n\t\tstate = active\n\t}\n}",
                &["state: running", "pid: 12345", "last exit code: (never exited)"],
            ),
            ("gui/501/brout = {\n\tstate = spawn scheduled\n\tlast exit code = 1\n}", &["state: spawn scheduled", "pid: unknown", "last exit code: 1", "see ", "service.stderr.log"]),
            ("launchctl changed its format", &["loaded (state unknown)", "pid: unknown", "last exit code: unknown"]),
            ("\tstate = running\n\tpid = not-a-pid\n", &["state: running", "pid: unknown"]),
        ];
        for (print, wants) in cases {
            a.set("BROUT_TEST_STATUS", print);
            let ran = a.service(&["status"]);
            assert!(ran.ok && wants.iter().all(|want| ran.stdout.contains(want)), "{ran:?}\nwant {wants:?}");
        }
        // Config edits after installation must not hide launchd's failure or logs.
        a.files.config("config.toml", "not valid TOML");
        a.set("BROUT_TEST_STATUS", "\tstate = spawn scheduled\n\tlast exit code = 1\n");
        let ran = a.service(&["status"]);
        assert!(!ran.ok && ran.stdout.contains("state: spawn scheduled") && ran.stdout.contains("service.stderr.log"), "{ran:?}");
    }

    #[test]
    fn failed_bootstrap_removes_the_plist() {
        let mut a = Account::new();
        a.set("BROUT_TEST_BOOTSTRAP_FAIL", "yes");
        let ran = a.service(&["install", "--config", &a.files.config("config.toml", "")]);
        assert!(!ran.ok && ran.stderr.contains("bootstrap failed"), "{ran:?}");
        assert!(!exists(a.plist()));
    }

    #[test]
    fn uninstall_without_a_plist() {
        let a = Account::new();
        std::fs::write(a.bin.join("loaded"), "").unwrap();
        let ran = a.service(&["uninstall"]);
        assert!(!ran.ok && ran.stderr.contains("still loaded") && ran.stderr.contains(a.home.to_str().unwrap()) && ran.stdout.is_empty(), "{ran:?}");
        let calls = std::fs::read_to_string(a.bin.join("calls")).unwrap();
        assert!(!calls.contains("bootout"), "uninstall touched another HOME's agent: {calls}");
    }

    #[test]
    fn installed_binary_diagnostics() {
        let a = Account::new();
        // A copy of the program that can go, as in a user's upgrade.
        let binary = a.files.dir.path().canonicalize().unwrap().join("brout");
        std::fs::copy(env!("CARGO_BIN_EXE_brout"), &binary).unwrap();
        let mut install = Command::new(&binary);
        install.args(["service", "install", "--config", &a.files.config("config.toml", "")]);
        let ran: Ran = a.with(install).output().unwrap().into();
        assert!(ran.ok, "{ran:?}");
        mode(&binary, 0o600);
        let shown = binary.to_str().unwrap();
        let ran = a.service(&["status"]);
        assert!(!ran.ok && ran.stderr.contains(shown) && ran.stderr.contains("not executable"), "{ran:?}");
        std::fs::remove_file(&binary).unwrap();
        let ran = a.service(&["status"]);
        assert!(!ran.ok && ran.stderr.contains(shown) && ran.stderr.contains("no such file"), "{ran:?}");
    }
}
