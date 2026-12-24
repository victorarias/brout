package main

import (
	"bufio"
	"bytes"
	"encoding/base64"
	"encoding/json"
	"errors"
	"fmt"
	"io"
	"math"
	"net"
	"net/http"
	"net/http/httptest"
	"os"
	"path/filepath"
	"regexp"
	"slices"
	"strconv"
	"strings"
	"sync"
	"time"
	"unicode/utf8"

	"github.com/victorarias/brout/gateway"
	"github.com/victorarias/brout/server"
)

// text is bytes as JSON: a string, or {"base64": ...} when they are not UTF-8.
type text []byte

func (t text) MarshalJSON() ([]byte, error) {
	if utf8.Valid(t) {
		return json.Marshal(string(t))
	}
	return json.Marshal(map[string]string{"base64": base64.StdEncoding.EncodeToString(t)})
}

// upstreamURL stands for the fake provider's address in configs and answers, and
// otherURL for the same provider under the name localhost.
const (
	upstreamURL = "http://upstream"
	otherURL    = "http://other"
)

// exchange is one HTTP request to a brout that serves casesConfig, and all that
// can be seen of its answer. The provider answers every call with Upstream, or
// every call after the first with Then.
type exchange struct {
	Name     string      `json:"name"`
	Upstream answer      `json:"upstream"`
	Then     *answer     `json:"then,omitempty"`
	Method   string      `json:"method"`
	Target   string      `json:"target"`
	Headers  [][2]string `json:"headers"`
	Body     text        `json:"body"`
	Want     answer      `json:"want"`
	Sent     []sent      `json:"sent"`
	After    text        `json:"after,omitempty"` // the document after a management request
}

type answer struct {
	Status  int               `json:"status"`
	Headers map[string]string `json:"headers,omitempty"`
	Body    text              `json:"body"`
}

type sent struct {
	Path    string            `json:"path"`
	Headers map[string]string `json:"headers"`
	Body    text              `json:"body"`
}

// seenHeaders are the headers of a call to a provider that brout decides.
var seenHeaders = []string{"Authorization", "Content-Type", "X-Api-Key", "X-Team"}

// upstream is a provider that answers what it is told and records each call.
type upstream struct {
	*httptest.Server
	mu     sync.Mutex
	answer func(body []byte) answer
	sent   []sent
}

func newUpstream() *upstream {
	u := &upstream{}
	u.Server = httptest.NewServer(http.HandlerFunc(func(w http.ResponseWriter, r *http.Request) {
		body, _ := io.ReadAll(r.Body)
		s := sent{Path: r.URL.RequestURI(), Headers: map[string]string{}, Body: body}
		for _, h := range seenHeaders {
			if v := r.Header.Get(h); v != "" {
				s.Headers[h] = v
			}
		}
		u.mu.Lock()
		u.sent = append(u.sent, s)
		a := u.answer(body)
		u.mu.Unlock()
		if a.Status == 0 {
			if conn, _, err := w.(http.Hijacker).Hijack(); err == nil {
				conn.Close()
			}
			return
		}
		for name, value := range a.Headers {
			value = strings.ReplaceAll(value, upstreamURL, u.URL)
			w.Header().Set(name, strings.ReplaceAll(value, otherURL, u.otherURL()))
		}
		w.WriteHeader(a.Status)
		w.Write(a.Body)
	}))
	return u
}

func (u *upstream) otherURL() string { return strings.Replace(u.URL, "127.0.0.1", "localhost", 1) }

// serve makes the provider answer as e says.
func (u *upstream) serve(e exchange) {
	u.mu.Lock()
	defer u.mu.Unlock()
	u.answer = func([]byte) answer {
		if e.Then != nil && len(u.sent) > 1 {
			return *e.Then
		}
		return e.Upstream
	}
}

func (u *upstream) take() []sent {
	u.mu.Lock()
	defer u.mu.Unlock()
	s := u.sent
	u.sent = nil
	return s
}

// raw sends one request byte for byte and reads the answer, so a target or a
// header that a client library would refuse still goes out.
func raw(addr, method, target string, headers [][2]string, body []byte) (answer, error) {
	conn, err := net.Dial("tcp", addr)
	if err != nil {
		return answer{}, err
	}
	defer conn.Close()
	var b bytes.Buffer
	fmt.Fprintf(&b, "%s %s HTTP/1.1\r\nConnection: close\r\nContent-Length: %d\r\n", method, target, len(body))
	host := false
	for _, h := range headers {
		host = host || h[0] == "Host"
		if h[1] != "-" { // Host: - sends none
			fmt.Fprintf(&b, "%s: %s\r\n", h[0], h[1])
		}
	}
	if !host {
		b.WriteString("Host: 127.0.0.1\r\n")
	}
	b.WriteString("\r\n")
	b.Write(body)
	// The server may answer and close before it has read a large body.
	go conn.Write(b.Bytes())
	resp, err := http.ReadResponse(bufio.NewReader(conn), &http.Request{Method: method})
	if err != nil {
		return answer{}, fmt.Errorf("%s %s: %w", method, target, err)
	}
	defer resp.Body.Close()
	got, err := io.ReadAll(resp.Body)
	if err != nil {
		return answer{}, err
	}
	a := answer{Status: resp.StatusCode, Headers: map[string]string{}, Body: got}
	for _, h := range []string{"Content-Type", "Location"} {
		if v := resp.Header.Get(h); v != "" {
			a.Headers[h] = v
		}
	}
	if resp.Header.Get("Brout-Request-Id") != "" {
		a.Headers["Brout-Request-Id"] = "set"
	}
	return a, nil
}

// durations are the one part of an answer that differs from run to run.
var durations = regexp.MustCompile(`"duration_ms":\d+`)

func (e *exchange) run(u *upstream) error {
	in := func(s string) string { return strings.ReplaceAll(s, upstreamURL, u.URL) }
	out := func(b []byte) []byte {
		b = bytes.ReplaceAll(b, []byte(u.otherURL()), []byte(otherURL))
		return bytes.ReplaceAll(b, []byte(u.URL), []byte(upstreamURL))
	}
	doc, _, err := gateway.ParseTOML([]byte(in(casesConfig)))
	if err != nil {
		return fmt.Errorf("%s: %w", e.Name, err)
	}
	g := gateway.New(gateway.Options{})
	if err := g.Apply(doc); err != nil {
		return fmt.Errorf("%s: %w", e.Name, err)
	}
	u.serve(*e)
	hs := httptest.NewServer(server.New(server.Options{Router: g, Manage: g}))
	defer hs.Close()
	got, err := raw(strings.TrimPrefix(hs.URL, "http://"), e.Method, e.Target, e.Headers, []byte(in(string(e.Body))))
	if err != nil {
		return fmt.Errorf("%s: %w", e.Name, err)
	}
	got.Body = durations.ReplaceAll(out(got.Body), []byte(`"duration_ms":0`))
	e.Want = got
	e.Sent = u.take()
	if strings.Contains(e.Target, "/v1/config") {
		after, _ := json.Marshal(g.Config())
		e.After = out(after)
	}
	return nil
}

// document is one config.toml text and what the gateway makes of it.
type document struct {
	Text      text     `json:"text"`
	JSON      text     `json:"json,omitempty"`
	TOML      string   `json:"toml,omitempty"`
	Host      []string `json:"host,omitempty"`
	Saved     string   `json:"saved,omitempty"` // the file after it is loaded and applied again
	Field     string   `json:"field,omitempty"`
	Error     string   `json:"error,omitempty"`
	FromTOML  bool     `json:"from_toml,omitempty"`  // the error is the TOML library's, whose words the port does not copy
	LoadField string   `json:"load_field,omitempty"` // what Reload of a file with this text answers
	LoadError string   `json:"load_error,omitempty"`
}

// environment is what api_key_env and headers_env find in the document cases.
var environment = map[string]string{"SET": "from-env", "EMPTY": ""}

func lookup(name string) (string, bool) { v, ok := environment[name]; return v, ok }

func (d *document) run(dir string) error {
	doc, host, err := gateway.ParseTOML(d.Text)
	if err != nil {
		d.Error = err.Error()
		if ferr, ok := errors.AsType[*gateway.FieldError](err); ok {
			d.Field = ferr.Field
		} else {
			d.FromTOML = true
		}
		return nil
	}
	d.JSON, _ = json.Marshal(doc)
	d.TOML, d.Host = string(doc.TOML()), host

	path := filepath.Join(dir, "config.toml")
	if err := os.WriteFile(path, d.Text, 0o600); err != nil {
		return err
	}
	g := gateway.New(gateway.Options{Store: gateway.File(path), Env: lookup})
	if err := g.Reload(); err != nil {
		d.LoadError = err.Error()
		if ferr, ok := errors.AsType[*gateway.FieldError](err); ok {
			d.LoadField = ferr.Field
		}
		return nil
	}
	if err := g.Apply(g.Config()); err != nil {
		return fmt.Errorf("applying %q as read: %w", d.Text, err)
	}
	saved, err := os.ReadFile(path)
	d.Saved = string(saved)
	return err
}

// values are small conversions of Go's own library that the port repeats.
type values struct {
	Quote     [][2]string `json:"quote"`
	Headers   [][2]string `json:"headers"`
	Floats    [][2]string `json:"floats"` // the bits in hexadecimal, and the JSON
	Durations []duration  `json:"durations"`
	NoProxy   string      `json:"no_proxy"`
	Direct    [][2]string `json:"direct"` // a URL, and whether NoProxy keeps the proxy out of it
}

// noProxy has an entry of each kind that NO_PROXY takes.
const noProxy = "192.0.2.1:80, *.star.test,.dot.test,plain.test,port.test:8080,10.0.0.0/8,[2001:db8::1]:443,2001:db8:1::/48,192.0.2.7,::ffff:192.0.2.9,UPPER.test,,:80,[::5],0.0.0.0/33"

// direct asks Go which calls take a proxy. Go reads the environment once, so this
// runs before anything calls a server.
func direct() ([][2]string, error) {
	for name, value := range map[string]string{"HTTP_PROXY": "http://proxy.test", "HTTPS_PROXY": "http://proxy.test", "NO_PROXY": noProxy} {
		if err := os.Setenv(name, value); err != nil {
			return nil, err
		}
		defer os.Unsetenv(name)
	}
	var out [][2]string
	for _, url := range []string{
		"http://192.0.2.1", "https://192.0.2.1", "http://192.0.2.1:81", "http://star.test", "http://a.star.test", "http://a.b.star.test", "http://dot.test", "http://a.dot.test", "http://plain.test", "http://a.plain.test", "http://xplain.test", "http://port.test", "http://port.test:8080", "http://a.port.test:8080",
		"http://10.1.2.3", "http://11.1.2.3", "https://[2001:db8::1]", "http://[2001:db8::1]", "http://[2001:db8:1::5]", "http://[2001:db8:2::5]", "http://192.0.2.7:99", "http://192.0.2.9", "http://upper.test", "http://UPPER.test", "http://[::5]", "http://localhost:1", "http://127.9.9.9", "http://[::1]", "http://a.localhost", "http://1.2.3.4", "http://plain.test.",
	} {
		req, err := http.NewRequest("GET", url, nil)
		if err != nil {
			return nil, err
		}
		proxy, err := http.ProxyFromEnvironment(req)
		if err != nil {
			return nil, err
		}
		out = append(out, [2]string{url, strconv.FormatBool(proxy == nil)})
	}
	return out, nil
}

type duration struct {
	Text   string `json:"text"`
	Nanos  int64  `json:"nanos"`
	String string `json:"string,omitempty"`
	Error  string `json:"error,omitempty"`
}

func libraryValues() values {
	v := values{NoProxy: noProxy}
	for _, s := range []string{"", "plain", "a \"b\" \\c", "tab\tline\nreturn\r\a\b\f\v", "\x00\x1f\x7f", "é 日本 🙂", "e\u0301", "\u0301", "\u00a0\u200b\u2028\ufeff\ufffd", "\U000e0001"} {
		v.Quote = append(v.Quote, [2]string{s, strconv.Quote(s)})
	}
	for _, h := range []string{"x-api-key", "X-API-KEY", "authorization", "content-type", "a", "", "x_y-z", "a b-c", "é-x", "-x-", "x--y", "WWW-authenticate", "x!#$-y"} {
		v.Headers = append(v.Headers, [2]string{h, http.CanonicalHeaderKey(h)})
	}
	for _, f := range []float64{0, math.Copysign(0, -1), 1, 0.98, 0.1, 1e-6, 9.99e-7, 1e-7, -1.5e-9, 1e20, 1e21, 1.7976931348623157e308, 5e-324, 123456789.125, 100, 0.30000000000000004, 1e-10} {
		b, _ := json.Marshal(f)
		v.Floats = append(v.Floats, [2]string{strconv.FormatUint(math.Float64bits(f), 16), string(b)})
	}
	for _, s := range []string{"4s", "0", "0s", "1.5s", "-4s", "+3m", "1h2m3.5s", "250ms", "1us", "1µs", "1μs", "7ns", "1.0000000001s", ".5s", "1.s", ".s", "", "s", "4", "4 s", "4x", "soon", "9223372036854775807ns", "9223372036854775808ns", "-9223372036854775808ns", "300000h", "1h1h", "100ms200us", "é", "3s!"} {
		d, err := time.ParseDuration(s)
		c := duration{Text: s, Nanos: int64(d)}
		if err != nil {
			c.Error = err.Error()
		} else {
			c.String = d.String()
		}
		v.Durations = append(v.Durations, c)
	}
	return v
}

// printable is Rust source: the ranges of code points that %q leaves as they
// are, by this Go's Unicode tables.
func printable() []byte {
	b := []byte("//! Written by go run ./internal/rustcases write.\n\n/// The ranges of code points that strconv.IsPrint accepts.\n#[rustfmt::skip]\npub const PRINTABLE: &[(u32, u32)] = &[\n")
	for from := rune(0); from <= utf8.MaxRune; from++ {
		if !strconv.IsPrint(from) {
			continue
		}
		to := from
		for strconv.IsPrint(to + 1) {
			to++
		}
		b = fmt.Appendf(b, "    (0x%x, 0x%x),\n", from, to)
		from = to
	}
	return append(b, "];\n"...)
}

// generate returns the files of the port that this Go code writes, by their
// path in rust/.
func generate() (map[string][]byte, error) {
	values := libraryValues()
	var err error
	if values.Direct, err = direct(); err != nil {
		return nil, err
	}
	u := newUpstream()
	defer u.Close()
	exchanges := exchangeCases()
	for i := range exchanges {
		if err := exchanges[i].run(u); err != nil {
			return nil, err
		}
	}
	dir, err := os.MkdirTemp("", "rustcases")
	if err != nil {
		return nil, err
	}
	defer os.RemoveAll(dir)
	documents := documentCases()
	for i := range documents {
		if err := documents[i].run(dir); err != nil {
			return nil, err
		}
	}
	files := map[string][]byte{"testdata/config.toml": []byte(casesConfig), "brout/src/golang/printable.rs": printable()}
	for name, v := range map[string]any{"testdata/exchanges.json": exchanges, "testdata/documents.json": documents, "testdata/values.json": values} {
		if files[name], err = lines(v); err != nil {
			return nil, err
		}
	}
	return files, nil
}

// lines encodes a list with one element on each line, so a diff shows the
// cases that changed.
func lines(v any) ([]byte, error) {
	data, err := json.Marshal(v)
	if err != nil {
		return nil, err
	}
	var items []json.RawMessage
	if json.Unmarshal(data, &items) != nil {
		return append(data, '\n'), nil
	}
	parts := make([][]byte, len(items))
	for i, item := range items {
		parts[i] = item
	}
	return slices.Concat([]byte("[\n"), bytes.Join(parts, []byte(",\n")), []byte("\n]\n")), nil
}
