package main

import (
	"bufio"
	"bytes"
	"errors"
	"fmt"
	"io"
	"os"
	"os/exec"
	"path/filepath"
	"regexp"
	"strings"
	"syscall"
)

// programs are the two brout programs that compare holds against each other.
type programs struct{ goBrout, rustBrout string }

// comparison counts what was compared and prints every difference.
type comparison struct {
	programs
	compared, different int
}

// compare runs both programs on the same work and prints every difference: each
// request of exchangeCases to a brout serve of its own, the commands that
// read files, and the commands that talk to a running server, with client and
// server from either program.
func compare(goBrout, rustBrout string) error {
	dir, err := os.MkdirTemp("", "rustcases")
	if err != nil {
		return err
	}
	defer os.RemoveAll(dir)
	u := newUpstream()
	defer u.Close()
	c := &comparison{programs: programs{goBrout, rustBrout}}
	for _, step := range []func(string, *upstream) error{c.exchanges, c.commands, c.conversations} {
		if err := step(dir, u); err != nil {
			return err
		}
	}
	fmt.Printf("%d compared, %d different\n", c.compared, c.different)
	if c.different > 0 {
		return errors.New("the programs differ")
	}
	return nil
}

func (c *comparison) check(name, goSays, rustSays string) {
	c.compared++
	if goSays != rustSays {
		c.different++
		fmt.Printf("DIFFERENT %s\n  go   %s\n  rust %s\n", name, goSays, rustSays)
	}
}

// changing are the parts of an output that differ from run to run, or that the
// port says in words of its own: why a call failed on the way.
var changing = []struct {
	part *regexp.Regexp
	with string
}{
	{regexp.MustCompile(`\d{8}-\d{6}-[0-9a-f]{6}`), "20261025-153012-7f3a9c"},
	{regexp.MustCompile(`\d{4}-\d\d-\d\dT\d\d:\d\d:\d\d(\.\d+)?Z`), "2026-10-25T15:30:12Z"},
	{regexp.MustCompile(`\d{4}-\d\d-\d\d \d\d:\d\d:\d\d`), "2026-10-25 15:30:12"},
	{regexp.MustCompile(`"duration_ms":( ?)\d+`), `"duration_ms":${1}0`},
	{regexp.MustCompile(`\b\d+ms( *)`), "0ms "},
	{regexp.MustCompile(`127\.0\.0\.1:\d+`), "127.0.0.1:7979"},
	{regexp.MustCompile(`failed to parse Location header .*?("}}|","duration_ms")`), "(why)$1"},
	{regexp.MustCompile(`(Post \\*"[^"]*": )[^;"\n]+`), "${1}(why)"},
}

func same(s string) string {
	for _, c := range changing {
		s = c.part.ReplaceAllString(s, c.with)
	}
	return s
}

// command is program with args, in a home of its own.
func command(program, home string, args ...string) *exec.Cmd {
	cmd := exec.Command(program, args...)
	cmd.Env = []string{"HOME=" + home, "PATH=" + os.Getenv("PATH")}
	return cmd
}

// run runs a command and returns all it says.
func run(program, home string, args ...string) string {
	var stdout, stderr bytes.Buffer
	cmd := command(program, home, args...)
	cmd.Stdout, cmd.Stderr = &stdout, &stderr
	err := cmd.Run()
	return same(fmt.Sprintf("%v\nstdout: %s\nstderr: %s", err, &stdout, &stderr))
}

// serving is a brout serve that runs.
type serving struct {
	cmd    *exec.Cmd
	addr   string
	stdout *bufio.Reader
	stderr bytes.Buffer
}

func serve(program, home, config string) (*serving, error) {
	s := &serving{cmd: command(program, home, "serve", "--config", config)}
	s.cmd.Stderr = &s.stderr
	out, err := s.cmd.StdoutPipe()
	if err != nil {
		return nil, err
	}
	if err := s.cmd.Start(); err != nil {
		return nil, err
	}
	s.stdout = bufio.NewReader(out)
	line, _ := s.stdout.ReadString('\n')
	addr, ok := strings.CutPrefix(strings.TrimSpace(line), "brout listening on http://")
	if !ok {
		s.cmd.Wait()
		return nil, fmt.Errorf("%s serve did not start: %s", program, &s.stderr)
	}
	s.addr = addr
	return s, nil
}

// stop ends the server and returns what else it printed and how it ended.
func (s *serving) stop() string {
	s.cmd.Process.Signal(syscall.SIGTERM)
	rest, _ := io.ReadAll(s.stdout)
	err := s.cmd.Wait()
	return same(fmt.Sprintf("%v\nstdout: %s\nstderr: %s", err, rest, &s.stderr))
}

// home makes a directory with a config that calls u and logs beside it.
func home(dir, name string, u *upstream) (home, config string, err error) {
	home = filepath.Join(dir, name)
	if err := os.MkdirAll(home, 0o700); err != nil {
		return "", "", err
	}
	config = filepath.Join(home, "config.toml")
	return home, config, os.WriteFile(config, []byte(configFor(home, "127.0.0.1:0", u)), 0o600)
}

func configFor(home, listen string, u *upstream) string {
	doc := strings.ReplaceAll(casesConfig, upstreamURL, u.URL)
	return fmt.Sprintf("listen = %q\n%s[log]\ndir = %q\n", listen, doc, filepath.Join(home, "logs"))
}

// logged is the text of the request log under home.
func logged(home string) string {
	files, _ := filepath.Glob(filepath.Join(home, "logs", "*.jsonl"))
	var out bytes.Buffer
	for _, file := range files {
		data, _ := os.ReadFile(file)
		out.Write(data)
	}
	return same(out.String())
}

// exchanges sends each request to a new brout serve of each program, and
// compares the answer, the calls to the provider and the request log.
func (c *comparison) exchanges(dir string, u *upstream) error {
	for i, e := range exchangeCases() {
		var says [2]string
		for j, program := range []string{c.goBrout, c.rustBrout} {
			// One name for both, so that a path in an answer is the same.
			home, config, err := home(dir, fmt.Sprintf("exchange-%d-%d", i, j), u)
			if err != nil {
				return err
			}
			s, err := serve(program, home, config)
			if err != nil {
				return err
			}
			u.serve(e)
			got, err := raw(s.addr, e.Method, e.Target, e.Headers, bytes.ReplaceAll(e.Body, []byte(upstreamURL), []byte(u.URL)))
			if err != nil {
				return fmt.Errorf("%s: %w", e.Name, err)
			}
			says[j] = same(fmt.Sprintf("%d %v %s\n", got.Status, got.Headers, got.Body))
			for _, sent := range u.take() {
				says[j] += fmt.Sprintf("  sent %s %v %s\n", sent.Path, sent.Headers, sent.Body)
			}
			says[j] += "  ended " + strings.ReplaceAll(s.stop(), home, "HOME") + "\n"
			says[j] += "  logged " + logged(home) + "\n"
			if data, _ := os.ReadFile(config); true {
				says[j] += "  config " + strings.ReplaceAll(string(data), home, "HOME")
			}
			says[j] = strings.NewReplacer(u.URL, upstreamURL, u.otherURL(), otherURL).Replace(says[j])
			os.RemoveAll(home)
		}
		c.check(e.Name, says[0], says[1])
		if strings.HasPrefix(e.Name, "recorded") {
			answer, _, _ := strings.Cut(says[1], "\n")
			fmt.Printf("%s: both programs answer\n  %s\n", e.Name, answer)
		}
	}
	return nil
}

// commands compares the commands that need no running server.
func (c *comparison) commands(dir string, u *upstream) error {
	home, config, err := home(dir, "commands", u)
	if err != nil {
		return err
	}
	entry := func(id, time, model, request, response string, status int, replayOf string) string {
		return fmt.Sprintf(`{"v":1,"id":%q,"time":%q,"duration_ms":7,"requested_model":"auto","model":%s,"status":%d,"attempts":[],"replay_of":%s,"request":%s,"response":%s}`+"\n", id, time, model, status, replayOf, request, response)
	}
	answered := `{"model":"ts/<m>","answers":{"a":{"type":"noul","noul":0.0005},"é":{"type":"choice","choice":"x","confidence":0.12345},"z":{"type":"score","score":2.5},"odd":{"type":"box"}},"usage":{}}`
	refused := `{"detail":{"error_type":"rejected","message":"no\nway"}}`
	log := entry("20261024-000000-aaaaaa", "2026-10-24T00:00:00Z", `"ts/m"`, `{"state":"x","questions":{"z":{},"a":{},"é":{},"odd":{},"none":{}},"empty":[],"none":{},"nested":[1,{"a":"\"{,"}]}`, answered, 200, "null")
	today := entry("20261025-153012-aaaaaa", "2026-10-25T15:30:12.5Z", "null", `"{\"state\": "`, refused, 422, `"20261024-000000-aaaaaa"`) +
		"\n  \n{\"v\":2}\n{\"v\":\"1\"}\nnot json\n[]\n{}\n" + `{"v":1,"id":3}` + "\n" + `{"v":1,"id":"20261025-153013-bbbbbb","status":"x"}` + "\n" +
		entry("20261025-153014-cccccc", "2026-10-25T15:30:14Z", "null", "null", refused, 400, "null") +
		entry("20261025-153015-dddddd", "2026-10-25T15:30:15Z", `"日本/é"`, "[1]", "{}", 200, "null") + `{"v":1,"id":"2026`
	logs := filepath.Join(home, "logs")
	if err := os.MkdirAll(filepath.Join(logs), 0o700); err != nil {
		return err
	}
	for name, text := range map[string]string{"2026-10-24.jsonl": log, "2026-10-25.jsonl": today, "notes.jsonl": "x", "2026-1-1.jsonl": "x"} {
		if err := os.WriteFile(filepath.Join(logs, name), []byte(text), 0o600); err != nil {
			return err
		}
	}
	for name, text := range map[string]string{
		"nokey.toml": "[providers.typesafe]\napi_key_env = \"UNSET\"\n", "unknown.toml": "retries = 3\n[a.\"b c\"]\nd = 1\n", "types.toml": "listen = 3\n", "routing.toml": "routing = [\"x\"]\n",
		"taken.toml": "listen = \"256.0.0.1:x\"\n", "denied.toml": "listen = \"127.0.0.1:1\"\n", "port.toml": "listen = \"127.0.0.1\"\n", "colons.toml": "listen = \"::1:0\"\n", "slashes.toml": "[log]\ndir = \"~//logs\"\n", "home.toml": "[log]\ndir = \"~/logs\"\n", "nolog.toml": "[log]\ndir = \"~/none\"\n", "empty.toml": "",
	} {
		if err := os.WriteFile(filepath.Join(home, name), []byte(text), 0o600); err != nil {
			return err
		}
	}
	for _, line := range []string{
		"", "version", "version x", "help", "-h", "--help", "bogus", "Serve", "serve -x", "serve --x=1", "serve --config", "serve -h", "serve --help", "serve ---config x", "serve -=x", "serve --config=HOME/missing.toml", "serve --config HOME",
		"serve --config HOME/nokey.toml", "serve --config HOME/unknown.toml", "serve --config HOME/types.toml", "serve --config HOME/routing.toml",
		"serve --config HOME/taken.toml", "serve --config HOME/denied.toml", "serve --config HOME/port.toml", "serve --config HOME/colons.toml", "logs --config HOME/slashes.toml", "logs --limit 99999999999999999999",
		"logs", "logs --config HOME/config.toml", "logs --config HOME/home.toml", "logs --config HOME/nolog.toml", "logs --config HOME/empty.toml", "logs --config HOME/unknown.toml", "logs --config HOME/nokey.toml", "logs x --config CONFIG", "logs --config CONFIG x",
		"logs --config CONFIG --limit 2", "logs -limit=1 -config CONFIG", "logs --limit 0 --config CONFIG", "logs --limit -1 --config CONFIG", "logs --limit x --config CONFIG", "logs --limit= --config CONFIG", "logs --limit", "logs -h",
		"logs show", "logs show --config CONFIG", "logs show x --config CONFIG", "logs show a b --config CONFIG", "logs show 20261024-000000-aaaaaa --config CONFIG", "logs show --config CONFIG 20261025-153012-aaaaaa", "logs show --config CONFIG -- 20261025-153014-cccccc",
		"logs show 20261025-153015-dddddd --config CONFIG", "logs show 20261025-000000-000000 --config CONFIG", "logs show 20270101-000000-000000 --config CONFIG", "logs show 20260230-000000-000000 --config CONFIG", "logs show 2026 --config CONFIG", "logs show é2026102 --config CONFIG", "logs show -h",
		"replay", "replay --config CONFIG", "replay x --config CONFIG", "replay a b", "replay 20261025-153014-cccccc --config CONFIG", "replay 20261025-153012-aaaaaa --model m --config CONFIG", "replay 20261025-153015-dddddd --model m --config CONFIG", "replay -h",
		"replay 20261024-000000-aaaaaa --config CONFIG --url http://127.0.0.1:1", "reload x", "reload -h", "reload --url http://127.0.0.1:1", "reload --config HOME/missing.toml", "reload --config HOME/types.toml", "test", "test a b", "test -h", "test ts/m --url http://127.0.0.1:1",
		"service", "service x", "service status x", "service status", "service status --config x", "service install", "service install -h", "service uninstall",
	} {
		args := strings.Fields(strings.NewReplacer("HOME", home, "CONFIG", config).Replace(line))
		c.check("brout "+line, run(c.goBrout, home, args...), run(c.rustBrout, home, args...))
	}
	return nil
}

// conversations compares client commands against a running server, with each
// program on each side.
func (c *comparison) conversations(dir string, u *upstream) error {
	var first []string
	for _, pair := range []programs{{c.goBrout, c.goBrout}, {c.goBrout, c.rustBrout}, {c.rustBrout, c.goBrout}, {c.rustBrout, c.rustBrout}} {
		says, err := converse(dir, pair.goBrout, pair.rustBrout, u)
		if err != nil {
			return err
		}
		if first == nil {
			first = says
		}
		for i := range says {
			c.check(fmt.Sprintf("client %s, server %s, step %d", pair.goBrout, pair.rustBrout, i), first[i], says[i])
		}
	}
	return nil
}

func converse(dir, client, server string, u *upstream) ([]string, error) {
	home, config, err := home(dir, "conversation", u)
	if err != nil {
		return nil, err
	}
	defer os.RemoveAll(home)
	s, err := serve(server, home, config)
	if err != nil {
		return nil, err
	}
	var says []string
	say := func(args ...string) { says = append(says, run(client, home, append(args, "--config", config)...)) }
	answers := func(a func(body []byte) answer) {
		u.mu.Lock()
		defer u.mu.Unlock()
		u.answer = a
	}
	recorded := func(body []byte) answer {
		if bytes.Contains(body, []byte("jev")) {
			return answer{Status: 200, Body: text(recordedTypeSafe)}
		}
		return answer{Status: 200, Body: text(recordedOpenAI)}
	}
	ask := func(body string) string {
		got, err := raw(s.addr, "POST", "/v1/systemone", nil, []byte(body))
		if err != nil {
			return err.Error()
		}
		says = append(says, same(string(got.Body)))
		data := []byte{}
		files, _ := filepath.Glob(filepath.Join(home, "logs", "*.jsonl"))
		for _, file := range files {
			data, _ = os.ReadFile(file)
		}
		lines := strings.Split(strings.TrimSpace(string(data)), "\n")
		return regexp.MustCompile(`\d{8}-\d{6}-[0-9a-f]{6}`).FindString(lines[len(lines)-1])
	}
	edit := func(text string) {
		if werr := os.WriteFile(config, []byte(text), 0o600); werr != nil && err == nil {
			err = werr
		}
	}

	edit(configFor(home, s.addr, u))
	answers(recorded)
	id := ask(decisionBody("ts/jev-latest", recordedState, questionsBody))
	say("logs")
	say("logs", "show", id)
	say("replay", id)
	say("replay", id, "--model", "oa/gpt-6-luna")
	say("replay", id, "--model", "none/<x>")
	broken := ask("{\"state\": \"\xff")
	say("replay", broken)
	say("logs", "show", broken)
	say("test", "ts/jev-latest")
	say("test", "none/x")
	say("reload")
	say("reload", "--url", "http://"+s.addr+"/")
	answers(func(body []byte) answer {
		if bytes.Contains(body, []byte("jev")) {
			return answer{Status: 529, Body: text(`{"detail":"overloaded"}`)}
		}
		return answer{Status: 0}
	})
	ask(decisionBody("auto", recordedState, questionsBody))
	say("replay", id)
	say("test", "ts/jev-latest")
	edit(strings.Replace(configFor(home, s.addr, u), "[providers.ts]", "[providers.other]", 1))
	say("reload")
	edit("listen = \"" + strings.Replace(s.addr, "127.0.0.1", "0.0.0.0", 1) + "\"\n[log]\ndir = \"~/logs\"\n")
	say("reload")
	say("logs")
	says = append(says, logged(home), s.stop())
	u.take()
	return says, err
}
