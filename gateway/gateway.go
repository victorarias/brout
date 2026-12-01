// Package gateway owns brout's document, the providers and routing list, and
// the live router built from it. brout serve runs one, and so can any program
// that hosts brout:
//
//	g := gateway.New(gateway.Options{Store: gateway.File(path), Env: os.LookupEnv})
//	if err := g.Reload(); err != nil {
//		return err // names the bad field
//	}
//	srv := server.New(server.Options{Router: g})
//
// Apply replaces the document with no restart: the next request runs on the
// new router, and a request already in flight finishes on the old one.
// Secrets are write-only: Config returns Kept in place of each one.
package gateway

import (
	"context"
	"encoding/json"
	"fmt"
	"maps"
	"net/http"
	"slices"
	"strings"
	"sync"
	"sync/atomic"
	"time"

	"github.com/victorarias/brout/decision"
	"github.com/victorarias/brout/provider"
	"github.com/victorarias/brout/provider/openai"
	"github.com/victorarias/brout/provider/systemone"
	"github.com/victorarias/brout/router"
)

// Store is where a host keeps the document.
type Store interface {
	Load() (Config, error) // every secret Set, never Kept
	Save(Config) error     // every secret Set
}

// Options configure a Gateway.
type Options struct {
	Store  Store                       // nil keeps the document in memory
	Env    func(string) (string, bool) // resolves api_key_env and headers_env; nil refuses them
	Client *http.Client                // makes the provider calls; nil makes one
	Clock  router.Clock                // nil is router.RealClock
}

// Gateway turns a document into a router, keeps the current router, and
// swaps it when the document changes. Decide, Routing, Config and Test never
// touch the store. Many goroutines may call every method at once.
type Gateway struct {
	opts    Options
	writing sync.Mutex // one Apply or Reload at a time
	current atomic.Pointer[snapshot]
}

// snapshot is a document that passed the rules and was saved, with the
// router built from it.
type snapshot struct {
	doc    Config
	router *router.Router
}

// New returns a gateway with an empty document, which answers an auto
// request with no_model_fits. Call Reload to load the store's document.
func New(opts Options) *Gateway {
	if opts.Client == nil {
		opts.Client = &http.Client{}
	}
	if opts.Clock == nil {
		opts.Clock = router.RealClock{}
	}
	g := &Gateway{opts: opts}
	r, err := g.build(Config{})
	if err != nil {
		panic(err) // the empty document breaks no rule
	}
	g.current.Store(&snapshot{router: r})
	return g
}

// Reload loads the document from the store, checks it and swaps to it. A
// refused document leaves the old one serving. With no store, Reload does
// nothing.
func (g *Gateway) Reload() error {
	if g.opts.Store == nil {
		return nil
	}
	g.writing.Lock()
	defer g.writing.Unlock()
	doc, err := g.opts.Store.Load()
	if err != nil {
		return err
	}
	doc = clone(doc)
	r, err := g.build(doc)
	if err != nil {
		return err
	}
	g.current.Store(&snapshot{doc: doc, router: r})
	return nil
}

// Apply replaces the document. Each Kept secret takes the stored value of
// the provider of the same name, and is refused when that provider's
// base_url or protocol changed. Apply checks the result by the rules of
// config.toml, saves it to the store and swaps to it. Applying calls no
// provider. A refused document, a *FieldError, or a failed save leaves the
// old one serving.
func (g *Gateway) Apply(doc Config) error {
	g.writing.Lock()
	defer g.writing.Unlock()
	doc, err := keep(clone(doc), g.current.Load().doc)
	if err != nil {
		return err
	}
	r, err := g.build(doc)
	if err != nil {
		return err
	}
	if g.opts.Store != nil {
		if err := g.opts.Store.Save(doc); err != nil {
			return err
		}
	}
	g.current.Store(&snapshot{doc: doc, router: r})
	return nil
}

// Config returns the current document with Kept in place of every secret.
func (g *Gateway) Config() Config {
	doc := clone(g.current.Load().doc)
	for name, p := range doc.Providers {
		if !p.APIKey.IsZero() {
			p.APIKey = Kept
		}
		for h, v := range p.Headers {
			if !v.IsZero() {
				p.Headers[h] = Kept
			}
		}
		doc.Providers[name] = p
	}
	return doc
}

// Decide answers req on the current router, as router.Router.Decide does.
func (g *Gateway) Decide(ctx context.Context, req decision.Request) (decision.Response, []router.Attempt, error) {
	return g.current.Load().router.Decide(ctx, req)
}

// Routing returns the current routing list.
func (g *Gateway) Routing() []string { return slices.Clone(g.current.Load().router.Routing()) }

// testRequest is the small question Test asks: one choice, which every
// provider brout knows accepts.
var testRequest = decision.Request{
	State: json.RawMessage(`"brout checks that a model answers."`),
	Questions: map[string]decision.Question{"check": {Type: decision.Choice, Instructions: json.RawMessage(`"Does the text mention a model?"`),
		Choices: []decision.Option{{Name: "yes"}, {Name: "no"}}}},
}

// Test sends one small choice question to model, such as
// "gateway/gpt-6-luna", and returns the attempt: Status 200 when the model
// answered, the provider's status or 0 and an Error when it did not. A model
// the current document cannot call, or no model, returns an attempt with
// Status 0 and the reason in Error.
func (g *Gateway) Test(ctx context.Context, model string) router.Attempt {
	if model == "" {
		return router.Attempt{Error: "name a model to test, such as typesafe/jev-latest"}
	}
	req := testRequest
	req.Model = model
	_, attempts, err := g.Decide(ctx, req)
	if len(attempts) > 0 {
		return attempts[len(attempts)-1]
	}
	a := router.Attempt{Model: model}
	if err != nil {
		a.Error = err.Error()
	}
	return a
}

// keep fills each Kept secret of doc from stored, the current document (D3).
func keep(doc, stored Config) (Config, error) {
	for _, name := range slices.Sorted(maps.Keys(doc.Providers)) {
		p := doc.Providers[name]
		old, had := stored.Providers[name]
		field := "providers." + name
		take := func(source string, secret, oldSecret Secret) (Secret, error) {
			switch {
			case secret != Kept:
				return secret, nil
			case !had || oldSecret.IsZero():
				return Secret{}, &FieldError{Field: source, Message: source + " is true, which keeps the stored secret, but none is stored; give the secret"}
			case p.BaseURL != old.BaseURL:
				return Secret{}, &FieldError{Field: source, Message: fmt.Sprintf("%s is true, which keeps the stored secret, but %s.base_url changed; give the secret again", source, field)}
			case p.Protocol != old.Protocol:
				return Secret{}, &FieldError{Field: source, Message: fmt.Sprintf("%s is true, which keeps the stored secret, but %s.protocol changed; give the secret again", source, field)}
			}
			return oldSecret, nil
		}
		var err error
		if p.APIKey, err = take(field+".api_key", p.APIKey, old.APIKey); err != nil {
			return Config{}, err
		}
		for _, h := range slices.Sorted(maps.Keys(p.Headers)) {
			if p.Headers[h], err = take(fmt.Sprintf("%s.headers.%q", field, h), p.Headers[h], old.Headers[h]); err != nil {
				return Config{}, err
			}
		}
		doc.Providers[name] = p
	}
	return doc, nil
}

// build turns a document into a router, by the rules config.toml has always
// had. Every error is a *FieldError.
func (g *Gateway) build(doc Config) (*router.Router, error) {
	timeout := time.Duration(doc.AttemptTimeout)
	switch {
	case timeout < 0:
		return nil, &FieldError{Field: "attempt_timeout", Message: fmt.Sprintf("attempt_timeout %q is not a positive duration such as \"4s\"", timeout.String())}
	case timeout == 0:
		timeout = DefaultAttemptTimeout
	}

	providers := map[string]provider.Provider{}
	for _, name := range slices.Sorted(maps.Keys(doc.Providers)) {
		p, err := g.adapter(name, doc.Providers[name])
		if err != nil {
			return nil, err
		}
		providers[name] = p
	}

	for i, id := range doc.Routing {
		field := fmt.Sprintf("routing[%d]", i)
		name, model, ok := strings.Cut(id, "/")
		if !ok || model == "" {
			return nil, &FieldError{Field: field, Message: fmt.Sprintf("routing entry %q is not a model id <provider>/<model>, such as typesafe/jev-latest", id)}
		}
		if _, ok := providers[name]; !ok {
			return nil, &FieldError{Field: field, Message: fmt.Sprintf("routing entry %q names provider %q, which has no [providers.%s] section", id, name, name)}
		}
	}
	return router.New(providers, slices.Clone(doc.Routing), timeout, g.opts.Clock), nil
}

// adapter checks one provider and makes its adapter, with its key and
// headers resolved.
func (g *Gateway) adapter(name string, p Provider) (provider.Provider, error) {
	field := "providers." + name
	fail := func(f, format string, args ...any) error {
		return &FieldError{Field: f, Message: fmt.Sprintf(format, args...)}
	}

	protocol := p.Protocol
	known, isBuiltin := builtin[name]
	switch {
	case p.Protocol == "" && isBuiltin:
		protocol = known
	case p.Protocol == "":
		return nil, fail(field, "[%s] is not a provider brout knows (typesafe, subq, openai); set protocol = \"openai\" or \"systemone\"", field)
	case p.Protocol != OpenAI && p.Protocol != SystemOne:
		return nil, fail(field+".protocol", "%s.protocol %q is not \"openai\" or \"systemone\"", field, p.Protocol)
	case isBuiltin && p.Protocol != known:
		return nil, fail(field+".protocol", "%s.protocol %q does not match the built-in %s provider, which speaks %q; drop protocol or rename the section", field, p.Protocol, name, known)
	}
	if !isBuiltin && protocol == SystemOne && p.BaseURL == "" {
		return nil, fail(field+".base_url", "%s needs base_url; a custom systemone provider has no default", field)
	}

	// A Kept secret here came from a store, which must hold values.
	unkept := func(source string, s Secret) error {
		if s == Kept {
			return fail(source, "%s is true, which keeps a stored secret, but the store holds none; give the secret", source)
		}
		return nil
	}
	if err := unkept(field+".api_key", p.APIKey); err != nil {
		return nil, err
	}
	key := p.APIKey.reveal()
	switch {
	case key != "" && p.APIKeyEnv != "":
		return nil, fail(field+".api_key", "%s sets both api_key and api_key_env; keep one", field)
	case p.APIKeyEnv != "":
		source := field + ".api_key_env"
		if g.opts.Env == nil {
			return nil, fail(source, "%s names %s; launchd does not inherit your shell environment; put the key in the config as api_key", source, p.APIKeyEnv)
		}
		if key, _ = g.opts.Env(p.APIKeyEnv); key == "" {
			return nil, fail(source, "%s names %s, which is not set in brout's environment (launchd does not pass on your shell's); put the key in the config as api_key", source, p.APIKeyEnv)
		}
	case key == "" && len(p.Headers) == 0 && len(p.HeadersEnv) == 0:
		return nil, fail(field, "%s needs api_key, api_key_env, headers or headers_env", field)
	}

	// set records where each header came from, by canonical name, so a
	// header set twice in any case is an error that names both places.
	headers := http.Header{}
	from := map[string]string{"Content-Type": "brout"}
	set := func(header, value, source string) error {
		canon := http.CanonicalHeaderKey(header)
		if prev, ok := from[canon]; ok {
			if prev == "brout" {
				return fail(source, "%s sets %s, which brout sets itself", source, canon)
			}
			return fail(source, "%s and %s both set the %s header; keep one", prev, source, canon)
		}
		from[canon] = source
		headers.Set(canon, value)
		return nil
	}
	if key != "" {
		source := field + ".api_key"
		if p.APIKeyEnv != "" {
			source += "_env"
		}
		set("Authorization", "Bearer "+key, source)
	}
	for _, h := range slices.Sorted(maps.Keys(p.Headers)) {
		source := fmt.Sprintf("%s.headers.%q", field, h)
		if err := unkept(source, p.Headers[h]); err != nil {
			return nil, err
		}
		if err := set(h, p.Headers[h].reveal(), source); err != nil {
			return nil, err
		}
	}
	for _, h := range slices.Sorted(maps.Keys(p.HeadersEnv)) {
		env := p.HeadersEnv[h]
		source := fmt.Sprintf("%s.headers_env.%q", field, h)
		if g.opts.Env == nil {
			return nil, fail(source, "%s names %s; launchd does not inherit your shell environment; put the value in the config under headers", source, env)
		}
		value, _ := g.opts.Env(env)
		if value == "" {
			return nil, fail(source, "%s names %s, which is not set in brout's environment; put the value in the config under headers", source, env)
		}
		if err := set(h, value, source); err != nil {
			return nil, err
		}
	}

	if protocol == OpenAI {
		baseURL := openai.DefaultBaseURL
		if p.BaseURL != "" {
			baseURL = p.BaseURL
		}
		return openai.New(name, baseURL, headers, g.opts.Client), nil
	}
	var spec systemone.Spec // a custom provider: the rules above require its base_url
	switch name {
	case "typesafe":
		spec = systemone.TypeSafe
	case "subq":
		spec = systemone.SubQ
	}
	if p.BaseURL != "" {
		spec.BaseURL = p.BaseURL
	}
	return systemone.New(name, spec, headers, g.opts.Client), nil
}

// clone copies doc's slices and maps, so a caller's later change to the
// document it passed or got does not reach the gateway.
func clone(doc Config) Config {
	doc.Routing = slices.Clone(doc.Routing)
	if doc.Providers == nil {
		return doc
	}
	providers := make(map[string]Provider, len(doc.Providers))
	for name, p := range doc.Providers {
		p.Headers = maps.Clone(p.Headers)
		p.HeadersEnv = maps.Clone(p.HeadersEnv)
		providers[name] = p
	}
	doc.Providers = providers
	return doc
}
