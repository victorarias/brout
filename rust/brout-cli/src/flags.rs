//! Command-line flags as Go's package flag reads them: -name value, --name value
//! or -name=value, before or after the other arguments.

use std::num::IntErrorKind;
use std::path::PathBuf;

use brout::golang::quote;

use crate::complain;

/// The flags of one command.
pub struct Flags {
    command: String,
    flags: Vec<Flag>,
}

struct Flag {
    name: &'static str,
    usage: &'static str,
    default: String,
    value: String,
    int: bool,
}

impl Flags {
    /// The flags of command, which has --config like every command.
    pub fn new(command: &str) -> Flags {
        let flags = Flags { command: command.into(), flags: Vec::new() };
        flags.text("config", crate::config::default_path().to_string_lossy().into(), "path to config.toml")
    }

    /// The flags of a command that takes none.
    pub fn none(command: &str) -> Flags {
        Flags { command: command.into(), flags: Vec::new() }
    }

    pub fn text(self, name: &'static str, default: String, usage: &'static str) -> Flags {
        self.with(Flag { name, usage, value: default.clone(), default, int: false })
    }

    pub fn int(self, name: &'static str, default: i64, usage: &'static str) -> Flags {
        self.with(Flag { name, usage, value: default.to_string(), default: default.to_string(), int: true })
    }

    fn with(mut self, flag: Flag) -> Flags {
        self.flags.push(flag);
        self.flags.sort_by_key(|flag| flag.name);
        self
    }

    pub fn get(&self, name: &str) -> &str {
        self.flags.iter().find(|flag| flag.name == name).map_or("", |flag| &flag.value)
    }

    pub fn config(&self) -> PathBuf {
        self.get("config").into()
    }

    /// Reads flags up to the first argument that is none, and returns the rest. A
    /// wrong flag prints how to use the command.
    pub fn parse<'a>(&mut self, mut args: &'a [String]) -> Result<&'a [String], String> {
        while let [first, rest @ ..] = args {
            if !first.starts_with('-') || first == "-" {
                break;
            }
            args = rest;
            if first == "--" {
                break;
            }
            let written = first.strip_prefix("--").unwrap_or(&first[1..]);
            if written.starts_with(['-', '=']) {
                return Err(self.wrong(format!("bad flag syntax: {first}")));
            }
            let (name, value) = match written.split_once('=') {
                Some((name, value)) => (name, Some(value)),
                None => (written, None),
            };
            let Some(i) = self.flags.iter().position(|flag| flag.name == name) else {
                if matches!(name, "help" | "h") {
                    complain(&self.usage());
                    return Err("flag: help requested".into());
                }
                return Err(self.wrong(format!("flag provided but not defined: -{name}")));
            };
            let value = match (value, args) {
                (Some(value), _) => value,
                (None, [value, rest @ ..]) => {
                    args = rest;
                    value
                }
                (None, []) => return Err(self.wrong(format!("flag needs an argument: -{name}"))),
            };
            if self.flags[i].int
                && let Err(err) = value.parse::<i64>()
            {
                let why = if matches!(err.kind(), IntErrorKind::PosOverflow | IntErrorKind::NegOverflow) { "value out of range" } else { "parse error" };
                return Err(self.wrong(format!("invalid value {} for flag -{name}: {why}", quote(value))));
            }
            self.flags[i].value = value.into();
        }
        Ok(args)
    }

    /// Parses flags that come before or after the positional arguments, so brout
    /// replay <id> --model m works as well as brout replay --model m <id>.
    pub fn parse_all(&mut self, mut args: &[String]) -> Result<Vec<String>, String> {
        let mut positional = Vec::new();
        loop {
            let [first, rest @ ..] = self.parse(args)? else { return Ok(positional) };
            positional.push(first.clone());
            args = rest;
        }
    }

    fn wrong(&self, message: String) -> String {
        complain(&format!("{message}\n{}", self.usage()));
        message
    }

    fn usage(&self) -> String {
        let mut out = format!("Usage of {}:\n", self.command);
        for flag in &self.flags {
            let (kind, default) = match flag.int {
                true => ("int", format!(" (default {})", flag.default)),
                false if flag.default.is_empty() => ("string", String::new()),
                false => ("string", format!(" (default {})", quote(&flag.default))),
            };
            out.push_str(&format!("  -{} {kind}\n    \t{}{default}\n", flag.name, flag.usage));
        }
        out
    }
}
