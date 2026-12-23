# brout in Rust

This directory holds brout in Rust: the same config, the same HTTP API, the same
commands and the same request log as the Go code beside it. The Go code is the
brout that is released and that other programs import. Nothing uses the Rust code
yet.

- `brout` is the library: `decision`, `provider`, `router`, `gateway` and
  `server`, one module for each Go package.
- `brout-cli` is the program: `cmd/brout`, with the config, the request log and
  the macOS service.

## Check the two against each other

Go says what is right. No expected value in the Rust tests that Go can print was
typed by a person.

```sh
# From the root of the repository. Writes rust/testdata and the table of
# printable characters from the Go code.
go run ./internal/rustcases write

# The Rust tests, which hold the port to those files.
(cd rust && cargo test --workspace && cargo clippy --workspace --all-targets)

# Runs both programs on every request and command line, and prints each
# difference in what they answer, print, send to a provider and log.
go build -o /tmp/brout-go ./cmd/brout
(cd rust && cargo build)
go run ./internal/rustcases compare /tmp/brout-go rust/target/debug/brout
```

`go test ./...` fails when the Go code no longer answers as `rust/testdata` says.
Write the files again, and change the port with it.

## Tasks and cancellation

The library starts no task that its caller cannot end. A request runs inside the
future of its connection, and `server::Life` holds what a server's owner decides:
when to stop taking requests, when to end the calls to providers, and which
requests still run. Dropping the future of a request is what a cancelled context is
in Go: the call to the provider stops.

## Differences from the Go code

Words that come from a library:

- Errors for invalid TOML syntax and TOML types name the same line in other words.
- The text after `Post "url": ` in an error for a provider that could not be
  reached, and the text for a base URL that does not parse.
- The text for a request body that stopped in the middle.
- The text for a connection that could not be accepted.

What a request or a config may contain:

- The TOML parser also accepts TOML 1.1.
- hyper refuses a malformed request before brout sees it, with an empty 400. That
  includes `<` and `>` in the request's path. Its limits on headers are its own.
- A `Host` with an IPv6 zone is refused.
- A `Content-Type` that gives a parameter twice is accepted.
- `-limit` takes decimal digits only. Go also takes `0x` and `0` prefixes.
- A log entry's time must be in UTC, as brout writes it.

How it runs:

- Calls to a provider say `User-Agent: brout`.
- A proxy setting that does not parse stops `brout serve` at start. Go fails each
  request.
- `REQUEST_METHOD` does not turn off `HTTP_PROXY`, a rule of Go's for CGI programs.
- Durations are read from the wall clock, or from the clock that the caller gives.
- The first signal to stop waits also for a request whose caller went away. The
  second signal ends it.
- Paths that `service install` writes are absolute, but keep a `..` they hold.
- The table of `brout logs` does not line up when a question's name has a tab or a
  newline.
