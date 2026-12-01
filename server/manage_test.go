package server_test

import (
	"context"
	"encoding/json"
	"net"
	"net/http"
	"net/http/httptest"
	"net/netip"
	"os"
	"path/filepath"
	"reflect"
	"strings"
	"sync"
	"testing"

	gw "github.com/victorarias/brout/gateway"
	"github.com/victorarias/brout/server"
)

// managed is a brout serve as cmd/brout runs it: one gateway behind both the
// decision API and the management API.
type managed struct {
	url  string
	mu   *sync.Mutex
	done *[]server.Exchange
}

func newManaged(t *testing.T, g *gw.Gateway) managed {
	t.Helper()
	m := managed{mu: &sync.Mutex{}, done: &[]server.Exchange{}}
	hs := httptest.NewServer(server.New(server.Options{
		Router: g,
		Manage: g,
		Finish: func(ex server.Exchange) {
			m.mu.Lock()
			defer m.mu.Unlock()
			*m.done = append(*m.done, ex)
		},
	}))
	t.Cleanup(hs.Close)
	m.url = hs.URL
	return m
}

// logged is how many requests reached the request log.
func (m managed) logged() int {
	m.mu.Lock()
	defer m.mu.Unlock()
	return len(*m.done)
}

// call sends a request with body, which may be "", as brout reload and
// brout test do: with Content-Type: application/json unless it is a GET.
func (m managed) call(t *testing.T, method, path, body string) reply {
	t.Helper()
	req, _ := http.NewRequest(method, m.url+path, strings.NewReader(body))
	if method != http.MethodGet {
		req.Header.Set("Content-Type", "application/json")
	}
	return do(t, req)
}

func (m managed) decide(t *testing.T, model string) reply {
	t.Helper()
	req, _ := http.NewRequest(http.MethodPost, m.url+"/v1/systemone", strings.NewReader(string(request(model))))
	req.Header.Set("Content-Type", "application/json")
	return do(t, req)
}

// configError checks the management error shape and returns its type, field
// and message.
func (r reply) configError(t *testing.T) (typ, field, message string) {
	t.Helper()
	detail, ok := r.body["detail"].(map[string]any)
	if !ok || len(r.body) != 1 {
		t.Fatalf("not brout's error shape: %s", r.raw)
	}
	typ, _ = detail["error_type"].(string)
	field, _ = detail["field"].(string)
	message, _ = detail["message"].(string)
	return typ, field, message
}

func sameJSON(t *testing.T, got []byte, want string) {
	t.Helper()
	var g, w any
	if err := json.Unmarshal(got, &g); err != nil {
		t.Fatalf("not JSON: %s", got)
	}
	if err := json.Unmarshal([]byte(want), &w); err != nil {
		t.Fatalf("want is not JSON: %s", want)
	}
	if !reflect.DeepEqual(g, w) {
		t.Errorf("\n got %s\nwant %s", got, want)
	}
}

func TestManageReadShowsTrueForEverySecret(t *testing.T) {
	m := newManaged(t, gw.New(gw.Options{}))
	put := m.call(t, http.MethodPut, "/v1/config", `{
		"routing": ["typesafe/jev-latest", "gateway/gpt-6-luna"],
		"attempt_timeout": "4s",
		"providers": {
			"typesafe": {"api_key": "sk-typesafe-value"},
			"gateway": {"protocol": "openai", "base_url": "https://gateway.example.com/openai",
				"headers": {"x-api-key": "gw-key-value", "x-team": "team-value"}}
		}
	}`)
	want := `{
		"routing": ["typesafe/jev-latest", "gateway/gpt-6-luna"],
		"attempt_timeout": "4s",
		"providers": {
			"typesafe": {"api_key": true},
			"gateway": {"protocol": "openai", "base_url": "https://gateway.example.com/openai",
				"headers": {"x-api-key": true, "x-team": true}}
		}
	}`
	if put.status != 200 {
		t.Fatalf("PUT: status %d: %s", put.status, put.raw)
	}
	sameJSON(t, put.raw, want)
	get := m.call(t, http.MethodGet, "/v1/config", "")
	if get.status != 200 {
		t.Fatalf("GET: status %d: %s", get.status, get.raw)
	}
	sameJSON(t, get.raw, want)
	for _, r := range []reply{put, get} {
		if strings.Contains(string(r.raw), "-value") {
			t.Errorf("an answer holds a secret value: %s", r.raw)
		}
	}
}

func TestManagePutAppliesToTheNextRequest(t *testing.T) {
	one, two := newFake(t, answers("jev-one")), newFake(t, answers("jev-two"))
	g := gw.New(gw.Options{})
	m := newManaged(t, g)
	if r := m.call(t, http.MethodPut, "/v1/config", `{"routing": ["one/jev-latest"],
		"providers": {"one": {"protocol": "systemone", "base_url": "`+one.URL+`", "api_key": "key-one"}}}`); r.status != 200 {
		t.Fatalf("first PUT: status %d: %s", r.status, r.raw)
	}
	if r := m.decide(t, ""); r.status != 200 || r.body["model"] != "one/jev-one" {
		t.Fatalf("before: status %d: %s", r.status, r.raw)
	}

	// Routing moves to a new provider; one keeps its stored key.
	if r := m.call(t, http.MethodPut, "/v1/config", `{"routing": ["two/jev-latest", "one/jev-latest"],
		"providers": {
			"one": {"protocol": "systemone", "base_url": "`+one.URL+`", "api_key": true},
			"two": {"protocol": "systemone", "base_url": "`+two.URL+`", "api_key": "key-two"}}}`); r.status != 200 {
		t.Fatalf("second PUT: status %d: %s", r.status, r.raw)
	}
	if r := m.decide(t, ""); r.status != 200 || r.body["model"] != "two/jev-two" {
		t.Errorf("after: status %d: %s", r.status, r.raw)
	}
	if r := m.decide(t, `"one/jev-latest"`); r.status != 200 {
		t.Errorf("one after: status %d: %s", r.status, r.raw)
	}
	if two.auth[0] != "Bearer key-two" || one.auth[len(one.auth)-1] != "Bearer key-one" {
		t.Errorf("sent keys: one %q, two %q", one.auth, two.auth)
	}
	if n := m.logged(); n != 3 {
		t.Errorf("the request log got %d exchanges; want the 3 decisions and no management request", n)
	}
}

func TestManagePutRefusedKeepsTheDocument(t *testing.T) {
	stored, other := newFake(t, answers("jev-stored")), newFake(t, answers("jev-other"))
	m := newManaged(t, gw.New(gw.Options{}))
	if r := m.call(t, http.MethodPut, "/v1/config", `{"routing": ["one/jev-latest"],
		"providers": {"one": {"protocol": "systemone", "base_url": "`+stored.URL+`", "api_key": "key-one"}}}`); r.status != 200 {
		t.Fatalf("PUT: status %d: %s", r.status, r.raw)
	}
	before := m.call(t, http.MethodGet, "/v1/config", "")

	cases := []struct {
		name, doc, field, message string
	}{
		{"routing names no provider", `{"routing": ["gatewy/gpt-6-luna"],
			"providers": {"one": {"protocol": "systemone", "base_url": "` + stored.URL + `", "api_key": true}}}`,
			"routing[0]", `routing entry "gatewy/gpt-6-luna" names provider "gatewy", which has no [providers.gatewy] section`},
		{"kept secret with a changed base_url", `{"routing": ["one/jev-latest"],
			"providers": {"one": {"protocol": "systemone", "base_url": "` + other.URL + `", "api_key": true}}}`,
			"providers.one.api_key", "providers.one.base_url changed; give the secret again"},
	}
	for _, c := range cases {
		t.Run(c.name, func(t *testing.T) {
			r := m.call(t, http.MethodPut, "/v1/config", c.doc)
			typ, field, msg := r.configError(t)
			if r.status != 422 || typ != "invalid_config" || field != c.field || !strings.Contains(msg, c.message) {
				t.Errorf("status %d: %s", r.status, r.raw)
			}
			if after := m.call(t, http.MethodGet, "/v1/config", ""); string(after.raw) != string(before.raw) {
				t.Errorf("the document changed:\n%s\nto\n%s", before.raw, after.raw)
			}
			if r := m.decide(t, ""); r.status != 200 || r.body["model"] != "one/jev-stored" {
				t.Errorf("decision after: status %d: %s", r.status, r.raw)
			}
		})
	}
	if other.calls() != 0 {
		t.Errorf("the other server got %d calls; a kept key must never reach it", other.calls())
	}

	for name, c := range map[string]struct{ body, message string }{
		"a host field":                     {`{"listen": "0.0.0.0:7979"}`, `unknown field "listen"`},
		"null":                             {`null`, "one JSON object"},
		"an array":                         {`[]`, "one JSON object"},
		"a second document after one":      {`{} {"providers": {"typesafe": {"api_key": "k"}}}`, "after the document"},
		"trailing text after the document": {`{"routing": []} x`, "after the document"},
	} {
		r := m.call(t, http.MethodPut, "/v1/config", c.body)
		if typ, _, msg := r.configError(t); r.status != 422 || typ != "invalid_request" || !strings.Contains(msg, c.message) {
			t.Errorf("%s: status %d: %s", name, r.status, r.raw)
		}
		if after := m.call(t, http.MethodGet, "/v1/config", ""); string(after.raw) != string(before.raw) {
			t.Errorf("%s: the document changed to %s", name, after.raw)
		}
	}
}

func TestManageTestReturnsTheAttempt(t *testing.T) {
	good, bad := newFake(t, answers("jev-good")), newFake(t, replies(401, `{"detail":"invalid API key"}`))
	g := gw.New(gw.Options{})
	if err := g.Apply(gw.Config{Routing: []string{"good/jev-latest"}, Providers: map[string]gw.Provider{
		"good": {Protocol: gw.SystemOne, BaseURL: good.URL, APIKey: gw.Set("k")},
		"bad":  {Protocol: gw.SystemOne, BaseURL: bad.URL, APIKey: gw.Set("wrong")},
	}}); err != nil {
		t.Fatal(err)
	}
	m := newManaged(t, g)

	r := m.call(t, http.MethodPost, "/v1/config/test", `{"model": "good/jev-latest"}`)
	if r.status != 200 || r.body["model"] != "good/jev-latest" || r.body["status"] != 200.0 || r.body["error"] != nil || r.body["duration_ms"] == nil {
		t.Errorf("good: status %d: %s", r.status, r.raw)
	}
	r = m.call(t, http.MethodPost, "/v1/config/test", `{"model": "bad/jev-latest"}`)
	if msg, _ := r.body["error"].(string); r.status != 200 || r.body["model"] != "bad/jev-latest" || r.body["status"] != 401.0 || !strings.Contains(msg, "invalid API key") {
		t.Errorf("bad: status %d: %s", r.status, r.raw)
	}
	if good.calls() != 1 || bad.calls() != 1 {
		t.Errorf("calls: good %d, bad %d", good.calls(), bad.calls())
	}
	if n := m.logged(); n != 0 {
		t.Errorf("the request log got %d exchanges from tests", n)
	}
}

func TestManageReloadReadsTheStore(t *testing.T) {
	fake := newFake(t, answers("x"))
	path := filepath.Join(t.TempDir(), "config.toml")
	write := func(text string) {
		if err := os.WriteFile(path, []byte(text), 0o600); err != nil {
			t.Fatal(err)
		}
	}
	provider := "[providers.typesafe]\napi_key = \"k\"\nbase_url = \"" + fake.URL + "\"\n"
	write("routing = [\"typesafe/jev-latest\"]\n" + provider)
	g := gw.New(gw.Options{Store: gw.File(path)})
	if err := g.Reload(); err != nil {
		t.Fatal(err)
	}
	m := newManaged(t, g)
	models := func() string {
		r := m.call(t, http.MethodGet, "/v1/models", "")
		return string(r.raw)
	}

	write("routing = [\"typesafe/jev-latest\", \"typesafe/jev-2\"]\n" + provider)
	if r := m.call(t, http.MethodPost, "/v1/config/reload", ""); r.status != 200 {
		t.Fatalf("reload: status %d: %s", r.status, r.raw)
	}
	reloaded := models()
	if !strings.Contains(reloaded, `"typesafe/jev-2"`) {
		t.Fatalf("models after reload: %s", reloaded)
	}

	for name, c := range map[string]struct{ text, field string }{
		"a rule":        {"routing = [\"gatewy/x\"]\n" + provider, "routing[0]"},
		"TOML syntax":   {"routing = [\n", ""},
		"unknown field": {"retries = 3\n" + provider, "retries"},
	} {
		t.Run(name, func(t *testing.T) {
			write(c.text)
			r := m.call(t, http.MethodPost, "/v1/config/reload", "")
			if typ, field, _ := r.configError(t); r.status != 422 || typ != "invalid_config" || field != c.field {
				t.Errorf("status %d: %s", r.status, r.raw)
			}
			if got := models(); got != reloaded {
				t.Errorf("models changed to %s", got)
			}
		})
	}
}

func TestManageRefusesWhatAWebPageOrAnotherMachineSends(t *testing.T) {
	fake := newFake(t, answers("x"))
	g := gw.New(gw.Options{})
	if err := g.Apply(gw.Config{Providers: map[string]gw.Provider{"typesafe": {BaseURL: fake.URL, APIKey: gw.Set("k")}}}); err != nil {
		t.Fatal(err)
	}
	srv := server.New(server.Options{Router: g, Manage: g})
	routes := []struct{ method, path, body string }{
		{http.MethodGet, "/v1/config", ""},
		{http.MethodPut, "/v1/config", `{"providers": {"openai": {"api_key": "k"}}}`},
		{http.MethodPost, "/v1/config/test", `{"model": "typesafe/jev-latest"}`},
		{http.MethodPost, "/v1/config/reload", ""},
	}
	// serve hands the handler a request as net/http does for one that
	// arrived on the local address local, with Host host and Content-Type
	// contentType.
	serve := func(method, path, body, local, host, contentType string) (status int, typ, message string) {
		t.Helper()
		req := httptest.NewRequest(method, "http://"+host+path, strings.NewReader(body))
		req.Host = host
		if contentType != "" {
			req.Header.Set("Content-Type", contentType)
		}
		addr := net.Addr(net.TCPAddrFromAddrPort(netip.MustParseAddrPort(local)))
		req = req.WithContext(context.WithValue(req.Context(), http.LocalAddrContextKey, addr))
		rec := httptest.NewRecorder()
		srv.ServeHTTP(rec, req)
		var e struct {
			Detail struct {
				ErrorType string `json:"error_type"`
				Message   string
			}
		}
		json.Unmarshal(rec.Body.Bytes(), &e)
		return rec.Code, e.Detail.ErrorType, e.Detail.Message
	}
	unchanged := func() {
		t.Helper()
		if _, ok := g.Config().Providers["openai"]; ok {
			t.Fatal("a refused PUT applied its document")
		}
	}

	for _, rt := range routes {
		for _, c := range []struct{ name, local, host, want string }{
			{"a foreign Host", "127.0.0.1:7979", "rebound.example:7979", `names "rebound.example:7979"`},
			{"a Host that only starts like loopback", "127.0.0.1:7979", "127.0.0.1.rebound.example", "Host is a loopback address or localhost"},
			{"no Host", "127.0.0.1:7979", "", "Host is a loopback address or localhost"},
			{"a non-loopback address", "192.168.1.20:7979", "127.0.0.1:7979", "arrived on 192.168.1.20:7979"},
		} {
			if status, typ, msg := serve(rt.method, rt.path, rt.body, c.local, c.host, "application/json"); status != 403 || typ != "forbidden" || !strings.Contains(msg, c.want) {
				t.Errorf("%s %s with %s: status %d, %s: %s", rt.method, rt.path, c.name, status, typ, msg)
			}
		}
	}
	unchanged()
	// An empty form posted by a page is the reload a page could send.
	for _, rt := range routes[1:] {
		for _, contentType := range []string{"", "text/plain", "application/x-www-form-urlencoded"} {
			if status, typ, msg := serve(rt.method, rt.path, rt.body, "127.0.0.1:7979", "127.0.0.1:7979", contentType); status != 403 || typ != "forbidden" || !strings.Contains(msg, "Content-Type: application/json") {
				t.Errorf("%s %s with Content-Type %q: status %d, %s: %s", rt.method, rt.path, contentType, status, typ, msg)
			}
		}
	}
	unchanged()
	if fake.calls() != 0 {
		t.Errorf("a refused test called the provider %d times", fake.calls())
	}

	// The same requests from a program on this machine are answered, so the
	// checks above are what refused them.
	for _, rt := range routes {
		for _, c := range []struct{ local, host string }{
			{"127.0.0.1:7979", "127.0.0.1:7979"}, {"127.0.0.1:7979", "localhost:7979"}, {"127.0.0.1:7979", "LOCALHOST"},
			{"127.0.0.1:7979", "[::1]:7979"}, {"[::1]:7979", "[::1]:7979"},
		} {
			if status, typ, msg := serve(rt.method, rt.path, rt.body, c.local, c.host, "application/json; charset=utf-8"); status != 200 {
				t.Errorf("%s %s on %s with Host %s: status %d, %s: %s", rt.method, rt.path, c.local, c.host, status, typ, msg)
			}
		}
	}
}

func TestManageNotServedWithoutManage(t *testing.T) {
	g := newGateway(t, setup{})
	for _, rt := range []struct{ method, path string }{
		{http.MethodGet, "/v1/config"}, {http.MethodPut, "/v1/config"},
		{http.MethodPost, "/v1/config/test"}, {http.MethodPost, "/v1/config/reload"},
	} {
		req, _ := http.NewRequest(rt.method, g.url+rt.path, strings.NewReader(`{"model": "typesafe/jev-latest"}`))
		req.Header.Set("Content-Type", "application/json")
		r := do(t, req)
		if typ, msg := r.errorOf(t); r.status != 404 || typ != "not_found" || !strings.Contains(msg, rt.method+" "+rt.path) {
			t.Errorf("%s %s: status %d: %s", rt.method, rt.path, r.status, r.raw)
		}
	}
}
