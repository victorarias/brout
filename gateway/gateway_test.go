package gateway_test

import (
	"context"
	"encoding/json"
	"errors"
	"fmt"
	"io"
	"net/http"
	"net/http/httptest"
	"os"
	"path/filepath"
	"runtime"
	"strings"
	"sync"
	"testing"
	"time"

	"github.com/victorarias/brout/decision"
	"github.com/victorarias/brout/gateway"
)

// stillClock never fires an attempt timeout, so a test decides when a call ends.
type stillClock struct{}

func (stillClock) Now() time.Time                              { return time.Unix(0, 0) }
func (stillClock) AfterFunc(time.Duration, func()) func() bool { return func() bool { return true } }

// fake is a System One provider on httptest. It records the Authorization
// header of each call and answers as model, unless handler says otherwise.
type fake struct {
	*httptest.Server
	mu   sync.Mutex
	auth []string
}

func newFake(t *testing.T, model string, handler http.HandlerFunc) *fake {
	t.Helper()
	f := &fake{}
	f.Server = httptest.NewServer(http.HandlerFunc(func(w http.ResponseWriter, r *http.Request) {
		f.mu.Lock()
		f.auth = append(f.auth, r.Header.Get("Authorization"))
		f.mu.Unlock()
		if handler != nil {
			handler(w, r)
			return
		}
		fmt.Fprintf(w, `{"model":%q,"answers":{"a":{"type":"noul","noul":0.5},"check":{"type":"choice","choice":"yes","confidence":1,"probabilities":{"yes":1}}},"usage":{"input_tokens":1,"output_tokens":1}}`, model)
	}))
	t.Cleanup(f.Close)
	return f
}

func (f *fake) lastAuth() string {
	f.mu.Lock()
	defer f.mu.Unlock()
	if len(f.auth) == 0 {
		return ""
	}
	return f.auth[len(f.auth)-1]
}

// s1 is a custom System One provider at f with key.
func s1(f *fake, key string) gateway.Provider {
	return gateway.Provider{Protocol: gateway.SystemOne, BaseURL: f.URL, APIKey: gateway.Set(key)}
}

var question = decision.Request{
	State:     json.RawMessage(`"x"`),
	Questions: map[string]decision.Question{"a": {Type: decision.Noul, Instructions: json.RawMessage(`"?"`)}},
}

func decide(t *testing.T, g *gateway.Gateway) string {
	t.Helper()
	res, _, err := g.Decide(context.Background(), question)
	if err != nil {
		t.Fatalf("decide: %v", err)
	}
	return res.Model
}

func newGateway(opts gateway.Options) *gateway.Gateway {
	opts.Clock = stillClock{}
	return gateway.New(opts)
}

// value is what a secret encodes as: its value, true for Kept, or null.
func value(s gateway.Secret) string {
	data, _ := json.Marshal(s)
	return string(data)
}

func fieldOf(t *testing.T, err error) string {
	t.Helper()
	var fe *gateway.FieldError
	if !errors.As(err, &fe) {
		t.Fatalf("err = %v, want a *gateway.FieldError", err)
	}
	return fe.Field
}

// An Apply changes which model the next request calls, with no restart,
// while a request already in flight finishes on the router it started on.
func TestApplySwapsTheRouterUnderLoad(t *testing.T) {
	arrived, release := make(chan struct{}), make(chan struct{})
	slow := newFake(t, "", func(w http.ResponseWriter, r *http.Request) {
		close(arrived)
		<-release
		io.WriteString(w, `{"model":"old-1","answers":{"a":{"type":"noul","noul":0.5}},"usage":{"input_tokens":1,"output_tokens":1}}`)
	})
	fresh := newFake(t, "new-1", nil)

	g := newGateway(gateway.Options{})
	if res, _, err := g.Decide(context.Background(), question); err == nil || !strings.Contains(err.Error(), "no_model_fits") {
		t.Fatalf("empty gateway: %v, %v", res, err)
	}
	if err := g.Apply(gateway.Config{Routing: []string{"old/m"}, Providers: map[string]gateway.Provider{"old": s1(slow, "k")}}); err != nil {
		t.Fatal(err)
	}
	inflight := make(chan string, 1)
	go func() {
		res, _, err := g.Decide(context.Background(), question)
		if err != nil {
			inflight <- err.Error()
			return
		}
		inflight <- res.Model
	}()
	<-arrived

	if err := g.Apply(gateway.Config{Routing: []string{"new/m"}, Providers: map[string]gateway.Provider{"new": s1(fresh, "k")}}); err != nil {
		t.Fatal(err)
	}
	if got := decide(t, g); got != "new/new-1" {
		t.Errorf("after apply: %s", got)
	}
	if got := g.Routing(); len(got) != 1 || got[0] != "new/m" {
		t.Errorf("routing %v", got)
	} else {
		got[0] = "changed/by-caller" // a caller's copy, not the gateway's
	}
	if got := decide(t, g); got != "new/new-1" || g.Routing()[0] != "new/m" {
		t.Errorf("after a caller changed Routing's slice: %s, %v", got, g.Routing())
	}
	close(release)
	if got := <-inflight; got != "old/old-1" {
		t.Errorf("in-flight request: %s", got)
	}
}

// Config never returns a secret value, in Go, JSON, TOML or fmt.
func TestConfigNeverReturnsASecret(t *testing.T) {
	f := newFake(t, "m", nil)
	g := newGateway(gateway.Options{})
	doc := gateway.Config{
		Routing: []string{"gateway/m"},
		Providers: map[string]gateway.Provider{"gateway": {
			Protocol: gateway.OpenAI, BaseURL: f.URL,
			APIKey:  gateway.Set("sk-secret-key"),
			Headers: map[string]gateway.Secret{"x-api-key": gateway.Set("secret-header"), "x-team": gateway.Set("secret-team")},
		}},
	}
	if err := g.Apply(doc); err != nil {
		t.Fatal(err)
	}
	got := g.Config()
	p := got.Providers["gateway"]
	if p.APIKey != gateway.Kept || p.Headers["x-api-key"] != gateway.Kept || p.Headers["x-team"] != gateway.Kept {
		t.Errorf("secrets: %#v", p)
	}
	data, err := json.Marshal(got)
	if err != nil {
		t.Fatal(err)
	}
	want := `{"routing":["gateway/m"],"providers":{"gateway":{"protocol":"openai","base_url":"` + f.URL + `","api_key":true,"headers":{"x-api-key":true,"x-team":true}}}}`
	if string(data) != want {
		t.Errorf("json %s\nwant %s", data, want)
	}
	type host struct{ doc gateway.Config } // fmt cannot call String on an unexported field
	key := doc.Providers["gateway"].APIKey
	for _, shown := range []string{string(data), string(got.TOML()), fmt.Sprintf("%v %+v %#v", got, got, got), fmt.Sprintf("%v %+v %#v", doc, doc, doc),
		fmt.Sprintf("%v %+v %#v", host{doc}, host{doc}, host{doc}), fmt.Sprintf("%s %q %v", key, key, []any{key})} {
		if strings.Contains(shown, "secret") {
			t.Errorf("a secret shows: %s", shown)
		}
	}
	// The document as read applies back, an empty header included.
	withEmpty := g.Config()
	withEmpty.Providers["gateway"].Headers["x-empty"] = gateway.Set("")
	if err := g.Apply(withEmpty); err != nil {
		t.Fatal(err)
	}
	if read := g.Config(); !read.Providers["gateway"].Headers["x-empty"].IsZero() {
		t.Errorf("an empty header reads as %s", value(read.Providers["gateway"].Headers["x-empty"]))
	} else if err := g.Apply(read); err != nil {
		t.Errorf("applying the document as read: %v", err)
	}
	got = g.Config()

	// A caller that changes the document it got changes nothing.
	got.Providers["gateway"].Headers["x-api-key"] = gateway.Set("changed")
	if g.Config().Providers["gateway"].Headers["x-api-key"] != gateway.Kept {
		t.Error("Config shares its maps with the gateway")
	}
}

// A kept secret stays with the base_url and protocol it was given for.
func TestApplyKeepsASecretOnlyForItsServer(t *testing.T) {
	f, other := newFake(t, "m", nil), newFake(t, "m", nil)
	g := newGateway(gateway.Options{})
	if err := g.Apply(gateway.Config{Routing: []string{"gw/m"}, Providers: map[string]gateway.Provider{"gw": {
		Protocol: gateway.SystemOne, BaseURL: f.URL, APIKey: gateway.Set("key-1"), Headers: map[string]gateway.Secret{"x-team": gateway.Set("team-1")},
	}}}); err != nil {
		t.Fatal(err)
	}

	// The document as read, applied back with a second routing entry.
	doc := g.Config()
	doc.Routing = append(doc.Routing, "gw/n")
	if err := g.Apply(doc); err != nil {
		t.Fatalf("apply with kept secrets: %v", err)
	}
	decide(t, g)
	if got := f.lastAuth(); got != "Bearer key-1" {
		t.Errorf("kept key sent as %q", got)
	}

	cases := map[string]struct {
		change func(*gateway.Provider)
		field  string
		want   string
	}{
		"base_url changed":            {func(p *gateway.Provider) { p.BaseURL = other.URL }, "providers.gw.api_key", "but providers.gw.base_url changed; give the secret again"},
		"protocol changed":            {func(p *gateway.Provider) { p.Protocol = gateway.OpenAI }, "providers.gw.api_key", "but providers.gw.protocol changed"},
		"header and base_url changed": {func(p *gateway.Provider) { p.BaseURL = other.URL; p.APIKey = gateway.Set("key-2") }, `providers.gw.headers."x-team"`, "base_url changed"},
		"no stored header":            {func(p *gateway.Provider) { p.Headers["x-new"] = gateway.Kept }, `providers.gw.headers."x-new"`, "none is stored"},
	}
	for name, c := range cases {
		t.Run(name, func(t *testing.T) {
			doc := g.Config()
			p := doc.Providers["gw"]
			c.change(&p)
			doc.Providers["gw"] = p
			err := g.Apply(doc)
			if fieldOf(t, err) != c.field || !strings.Contains(err.Error(), c.want) {
				t.Errorf("err = %v, want %s: %s", err, c.field, c.want)
			}
		})
	}
	// A new value for every secret moves the provider.
	if err := g.Apply(gateway.Config{Routing: []string{"gw/m"}, Providers: map[string]gateway.Provider{"gw": {
		Protocol: gateway.SystemOne, BaseURL: other.URL, APIKey: gateway.Set("key-2"),
	}}}); err != nil {
		t.Fatal(err)
	}
	decide(t, g)
	if got := other.lastAuth(); got != "Bearer key-2" {
		t.Errorf("moved provider sent %q", got)
	}
}

// A refused Apply or Reload leaves the old document serving.
func TestRefusedChangesKeepTheOldDocument(t *testing.T) {
	f := newFake(t, "m", nil)
	path := filepath.Join(t.TempDir(), "config.toml")
	write := func(text string) {
		t.Helper()
		if err := os.WriteFile(path, []byte(text), 0o600); err != nil {
			t.Fatal(err)
		}
	}
	write("routing = [\"good/m\"]\n[providers.good]\nprotocol = \"systemone\"\nbase_url = \"" + f.URL + "\"\napi_key = \"k\"\n")
	g := newGateway(gateway.Options{Store: gateway.File(path)})
	if err := g.Reload(); err != nil {
		t.Fatal(err)
	}
	before := g.Config()

	bad := g.Config()
	bad.Routing = []string{"good/m", "gatewy/gpt-6-luna"}
	err := g.Apply(bad)
	if fieldOf(t, err) != "routing[1]" || err.Error() != `routing entry "gatewy/gpt-6-luna" names provider "gatewy", which has no [providers.gatewy] section` {
		t.Errorf("apply: %v", err)
	}
	write("routing = [\"good/m\"]\n[providers.good]\nprotocol = \"grpc\"\napi_key = \"k\"\n")
	if err := g.Reload(); fieldOf(t, err) != "providers.good.protocol" {
		t.Errorf("reload: %v", err)
	}
	write("routing = [")
	if err := g.Reload(); err == nil {
		t.Error("reload of a broken file passed")
	}

	if got := decide(t, g); got != "good/m" {
		t.Errorf("serving %s", got)
	}
	after, _ := json.Marshal(g.Config())
	want, _ := json.Marshal(before)
	if string(after) != string(want) {
		t.Errorf("document %s, want %s", after, want)
	}
}

// failingStore refuses every Save.
type failingStore struct{ doc gateway.Config }

func (s failingStore) Load() (gateway.Config, error) { return s.doc, nil }
func (failingStore) Save(gateway.Config) error       { return errors.New("disk full") }

// A failed Save refuses the Apply and leaves the old document serving.
func TestFailedSaveKeepsTheOldDocument(t *testing.T) {
	a, b := newFake(t, "a-1", nil), newFake(t, "b-1", nil)
	g := newGateway(gateway.Options{Store: failingStore{gateway.Config{Routing: []string{"a/m"}, Providers: map[string]gateway.Provider{"a": s1(a, "k")}}}})
	if err := g.Reload(); err != nil {
		t.Fatal(err)
	}
	err := g.Apply(gateway.Config{Routing: []string{"b/m"}, Providers: map[string]gateway.Provider{"b": s1(b, "k")}})
	if err == nil || err.Error() != "disk full" {
		t.Errorf("apply: %v", err)
	}
	if got := decide(t, g); got != "a/a-1" || g.Routing()[0] != "a/m" {
		t.Errorf("serving %s, routing %v", got, g.Routing())
	}
}

// A host with no Env refuses a document that names environment variables.
func TestEnvironmentNamesNeedEnv(t *testing.T) {
	f := newFake(t, "m", nil)
	doc := gateway.Config{Routing: []string{"gw/m"}, Providers: map[string]gateway.Provider{"gw": {
		Protocol: gateway.SystemOne, BaseURL: f.URL, APIKeyEnv: "GW_KEY", HeadersEnv: map[string]string{"x-team": "GW_TEAM"},
	}}}
	err := newGateway(gateway.Options{}).Apply(doc)
	if fieldOf(t, err) != "providers.gw.api_key_env" || !strings.Contains(err.Error(), "providers.gw.api_key_env names GW_KEY; launchd does not inherit your shell environment") {
		t.Errorf("api_key_env: %v", err)
	}
	doc.Providers["gw"] = gateway.Provider{Protocol: gateway.SystemOne, BaseURL: f.URL, HeadersEnv: map[string]string{"x-team": "GW_TEAM"}}
	err = newGateway(gateway.Options{}).Apply(doc)
	if fieldOf(t, err) != `providers.gw.headers_env."x-team"` || !strings.Contains(err.Error(), "put the value in the config under headers") {
		t.Errorf("headers_env: %v", err)
	}

	env := map[string]string{"GW_KEY": "from-env"}
	g := newGateway(gateway.Options{Env: func(name string) (string, bool) { v, ok := env[name]; return v, ok }})
	doc.Providers["gw"] = gateway.Provider{Protocol: gateway.SystemOne, BaseURL: f.URL, APIKeyEnv: "GW_KEY"}
	if err := g.Apply(doc); err != nil {
		t.Fatal(err)
	}
	decide(t, g)
	if got := f.lastAuth(); got != "Bearer from-env" {
		t.Errorf("sent %q", got)
	}
}

// The file store keeps the host fields, writes mode 600, and serves a hand
// edit after Reload.
func TestFileStore(t *testing.T) {
	a, b := newFake(t, "a-1", nil), newFake(t, "b-1", nil)
	path := filepath.Join(t.TempDir(), "config.toml")
	original := `# my comment
listen = "127.0.0.1:7990"
routing = ["a/m"]

[providers.a]
protocol = "systemone"
base_url = "` + a.URL + `"
api_key = "key-a"

[log]
enabled = false
dir = "~/brout-logs"
`
	if err := os.WriteFile(path, []byte(original), 0o644); err != nil {
		t.Fatal(err)
	}
	g := newGateway(gateway.Options{Store: gateway.File(path)})
	if err := g.Reload(); err != nil {
		t.Fatal(err)
	}

	doc := g.Config()
	doc.Routing = []string{"b/m", "a/m"}
	doc.AttemptTimeout = gateway.Duration(3 * time.Second)
	doc.Providers["b"] = gateway.Provider{Protocol: gateway.SystemOne, BaseURL: b.URL, Headers: map[string]gateway.Secret{"x-api-key": gateway.Set("key b")}}
	if err := g.Apply(doc); err != nil {
		t.Fatal(err)
	}
	data, err := os.ReadFile(path)
	if err != nil {
		t.Fatal(err)
	}
	saved, host, err := gateway.ParseTOML(data)
	if err != nil {
		t.Fatalf("saved file: %v\n%s", err, data)
	}
	if strings.Join(host, ",") != "listen,log" || !strings.Contains(string(data), `listen = "127.0.0.1:7990"`) ||
		!strings.Contains(string(data), "enabled = false") || !strings.Contains(string(data), `dir = "~/brout-logs"`) {
		t.Errorf("host fields lost:\n%s", data)
	}
	if value(saved.Providers["a"].APIKey) != `"key-a"` || value(saved.Providers["b"].Headers["x-api-key"]) != `"key b"` ||
		strings.Join(saved.Routing, ",") != "b/m,a/m" || saved.AttemptTimeout != gateway.Duration(3*time.Second) {
		t.Errorf("saved document:\n%s", data)
	}
	if runtime.GOOS != "windows" {
		if info, err := os.Stat(path); err != nil || info.Mode().Perm() != 0o600 {
			t.Errorf("mode %v, %v", info.Mode(), err)
		}
	}
	if entries, _ := os.ReadDir(filepath.Dir(path)); len(entries) != 1 {
		t.Errorf("save left files: %v", entries)
	}
	// Saving the same document again writes the same bytes.
	if err := g.Apply(g.Config()); err != nil {
		t.Fatal(err)
	}
	if again, _ := os.ReadFile(path); string(again) != string(data) {
		t.Errorf("second save:\n%s\nfirst:\n%s", again, data)
	}

	// A hand edit, then Reload.
	edited := strings.Replace(string(data), `routing = ["b/m", "a/m"]`, `routing = ["a/m"]`, 1)
	if edited == string(data) {
		t.Fatalf("routing line not found in:\n%s", data)
	}
	if err := os.WriteFile(path, []byte(edited), 0o600); err != nil {
		t.Fatal(err)
	}
	if got := decide(t, g); got != "b/b-1" {
		t.Errorf("before reload: %s", got)
	}
	if err := g.Reload(); err != nil {
		t.Fatal(err)
	}
	if got := decide(t, g); got != "a/a-1" {
		t.Errorf("after reload: %s", got)
	}

	// A file must hold its secrets: true in place of one is refused.
	if err := os.WriteFile(path, []byte(strings.Replace(edited, `api_key = "key-a"`, "api_key = true", 1)), 0o600); err != nil {
		t.Fatal(err)
	}
	if err := g.Reload(); fieldOf(t, err) != "providers.a.api_key" || !strings.Contains(err.Error(), "a config file must hold the secret itself") {
		t.Errorf("kept in a file: %v", err)
	}
}

// Save through a symbolic link writes the file it points to and keeps the link.
func TestFileStoreKeepsASymlink(t *testing.T) {
	dir := t.TempDir()
	target, link := filepath.Join(dir, "dotfiles.toml"), filepath.Join(dir, "config.toml")
	if err := os.WriteFile(target, []byte("listen = \"127.0.0.1:7990\"\n"), 0o600); err != nil {
		t.Fatal(err)
	}
	if err := os.Symlink(target, link); err != nil {
		t.Skip("no symlinks here:", err)
	}
	if err := newGateway(gateway.Options{Store: gateway.File(link)}).Apply(gateway.Config{Routing: []string{"typesafe/jev-latest"}, Providers: map[string]gateway.Provider{"typesafe": {APIKey: gateway.Set("k")}}}); err != nil {
		t.Fatal(err)
	}
	if info, err := os.Lstat(link); err != nil || info.Mode()&os.ModeSymlink == 0 {
		t.Fatalf("link replaced: %v, %v", info, err)
	}
	data, _ := os.ReadFile(target)
	if !strings.Contains(string(data), "typesafe/jev-latest") || !strings.Contains(string(data), `listen = "127.0.0.1:7990"`) {
		t.Errorf("target:\n%s", data)
	}
}

// ParseTOML reads true as Kept, names the host fields, and refuses unknown fields.
func TestParseTOML(t *testing.T) {
	doc, host, err := gateway.ParseTOML([]byte("listen = \"x\"\nrouting = [\"gw/m\"]\n[providers.gw]\napi_key = true\nheaders = { x-team = true, x-id = \"v\" }\n"))
	if err != nil {
		t.Fatal(err)
	}
	p := doc.Providers["gw"]
	if strings.Join(host, ",") != "listen" || p.APIKey != gateway.Kept || p.Headers["x-team"] != gateway.Kept || value(p.Headers["x-id"]) != `"v"` {
		t.Errorf("doc %#v, host %v", doc, host)
	}
	if round, _, err := gateway.ParseTOML(doc.TOML()); err != nil || string(round.TOML()) != string(doc.TOML()) {
		t.Errorf("round trip: %v\n%s", err, doc.TOML())
	}
	if _, _, err := gateway.ParseTOML([]byte("retries = 3\n")); fieldOf(t, err) != "retries" || err.Error() != "unknown field retries" {
		t.Errorf("unknown field: %v", err)
	}
	if _, _, err := gateway.ParseTOML([]byte("[providers.gw]\napi_key = false\n")); err == nil {
		t.Error("api_key = false parsed")
	}
}

// Test sends one question to the named model and returns the attempt.
func TestTest(t *testing.T) {
	good := newFake(t, "m", nil)
	refuses := newFake(t, "", func(w http.ResponseWriter, r *http.Request) {
		w.WriteHeader(401)
		io.WriteString(w, `{"detail":{"error_type":"invalid_api_key","message":"bad key"}}`)
	})
	g := newGateway(gateway.Options{})
	if err := g.Apply(gateway.Config{Providers: map[string]gateway.Provider{"good": s1(good, "k"), "bad": s1(refuses, "k")}}); err != nil {
		t.Fatal(err)
	}
	if a := g.Test(context.Background(), "good/m"); a.Model != "good/m" || a.Status != 200 || a.Error != "" {
		t.Errorf("good: %+v", a)
	}
	if a := g.Test(context.Background(), "bad/m"); a.Status != 401 || !strings.Contains(a.Error, "bad/m answered 401: invalid_api_key: bad key") {
		t.Errorf("bad: %+v", a)
	}
	if a := g.Test(context.Background(), "none/m"); a.Status != 0 || !strings.Contains(a.Error, "not configured") {
		t.Errorf("unconfigured: %+v", a)
	}
	if a := g.Test(context.Background(), ""); a.Status != 0 || a.Error == "" {
		t.Errorf("no model: %+v", a)
	}
}
