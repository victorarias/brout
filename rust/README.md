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
- The text for a request body or a provider's answer that stopped in the middle.
- The text for a connection that could not be accepted, and for a `listen` that is not
  an address.
- Errors for a plist that `service install` did not write.

What a request or a config may contain:

- The TOML parser also accepts TOML 1.1.
- hyper refuses a malformed request before brout sees it, with an empty 400. That
  includes `<` and `>` in the request's path. Its limits on headers are its own.
- A `Host` with an IPv6 zone is refused.
- A redirect to the clean form of a path keeps the caller's spelling of its escapes.
  Go rewrites `%2e`, `'` and lowercase digits, and drops a `?` with nothing after it.
- `CONNECT`, and a target such as `http://host` with no path or
  `http://user@host/path`, get other error answers than Go gives.
- In an error that quotes a header, a byte that is not UTF-8 shows as the replacement
  character. Go shows it as `\xe9`.
- A `Content-Type` that gives a parameter twice is accepted.
- A port in `listen` is a number. Go also takes names, such as `http-alt`.
- Paths in arguments are UTF-8.
- `-limit` takes decimal digits only. Go also takes `0x` and `0` prefixes.
- A log entry's time must be in UTC, as brout writes it.

How it runs:

- Calls to a provider say `User-Agent: brout` and `Accept: */*`, and a call that
  follows a redirect names no `Referer`.
- An answer of a provider may have 4096 headers. Go limits their size, to 10 MiB.
- A proxy setting that does not parse stops `serve`, `service install` and each
  command that calls a running brout. Go fails only the calls that take the proxy.
- `REQUEST_METHOD` does not turn off `HTTP_PROXY`, a rule of Go's for CGI programs.
- Durations are read from the wall clock, or from the clock that the caller gives.
- A stop waits also for a request whose caller went away, to log it.
- A caller that closes its side of the connection after its request gets no answer.
  Go answers it, but ends a decision as cancelled, with 499.
- When stdout or stderr is a pipe that nobody reads, brout carries on without it. Go
  ends on SIGPIPE.
- A connection to a provider, or to brout from its commands, may take 30 s with TLS.
  Go gives the connection 30 s and TLS another 10 s.
- Paths that `service install` writes are absolute, but keep a `..` they hold.
- The table of `brout logs` does not line up when a question's name has a tab or a
  newline.
