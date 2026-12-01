package gateway

import (
	"bytes"
	"encoding/json"
	"errors"
	"fmt"
	"strings"
	"time"

	"github.com/BurntSushi/toml"
)

// DefaultAttemptTimeout bounds one call to one provider. It must sit past
// measured provider latency and well under the TypeSafe SDK's 10 s attempt
// timeout (F5), or a hanging first attempt never reaches failover.
//
// Receipt (C3, 2026-10-25, scripts/latency.sh: typesafe/jev-latest answering
// as jev-1.14.0, 3 questions, 10 runs per row, curl's time_total):
//
//	                                  direct to TypeSafe   through brout
//	short state (370 tokens)          0.22 to 0.85 s       0.17 to 0.38 s
//	long state (30,581 tokens)        0.50 to 0.75 s       0.38 to 0.46 s
//
// jev takes at most about 32.8K input tokens, so the long state sits near
// the largest request TypeSafe answers. 4 s is about 5 times the slowest run
// and leaves 6 s of the SDK's 10 s for a second routing model.
//
// openai/gpt-6-luna through brout (C4, 2026-10-25, same script and runs):
// short state (402 tokens) 0.16 to 0.33 s; long state (29,085 tokens) 0.16
// to 0.43 s; 40 long states that were each unique, so OpenAI could not cache
// them, 0.24 to 0.72 s. The slowest call seen was the session's first, direct
// to OpenAI: 2.7 s for a short state. 4 s stays past it.
const DefaultAttemptTimeout = 4 * time.Second

// Config is a document: the providers brout calls and the order an auto
// request tries their models in. It has one shape in Go, in TOML
// (ParseTOML and Config.TOML) and in JSON (encoding/json).
type Config struct {
	Routing        []string            `json:"routing,omitempty"`        // model ids "<provider>/<model>", tried in order by an auto request
	AttemptTimeout Duration            `json:"attempt_timeout,omitzero"` // bounds each attempt; zero means DefaultAttemptTimeout
	Providers      map[string]Provider `json:"providers,omitempty"`      // keyed by provider name, the prefix of its model ids
}

// Provider is one upstream API. A provider named typesafe, subq or openai is
// built in and needs no Protocol; any other name must set one.
type Provider struct {
	Protocol   Protocol          `json:"protocol,omitempty"`
	BaseURL    string            `json:"base_url,omitempty"`    // "" for the built-in provider's own; required for a custom systemone provider
	APIKey     Secret            `json:"api_key,omitzero"`      // sent as Authorization: Bearer <key>
	APIKeyEnv  string            `json:"api_key_env,omitempty"` // names an environment variable that holds the key
	Headers    map[string]Secret `json:"headers,omitempty"`     // header name to value, sent on every request
	HeadersEnv map[string]string `json:"headers_env,omitempty"` // header name to the environment variable that holds its value
}

// Protocol is the wire a provider speaks.
type Protocol string

const (
	OpenAI    Protocol = "openai"    // OpenAI's POST /v1/decisions
	SystemOne Protocol = "systemone" // POST /v1/systemone
)

// builtin maps the providers brout knows by name to their protocol. Any
// other section names its protocol.
var builtin = map[string]Protocol{"typesafe": SystemOne, "subq": SystemOne, "openai": OpenAI}

// Duration is a time.Duration that encodes as text, such as "4s".
type Duration time.Duration

// MarshalText encodes d as time.Duration.String does.
func (d Duration) MarshalText() ([]byte, error) { return []byte(time.Duration(d).String()), nil }

// UnmarshalText parses a duration such as "4s".
func (d *Duration) UnmarshalText(text []byte) error {
	v, err := time.ParseDuration(string(text))
	if err != nil {
		return err
	}
	*d = Duration(v)
	return nil
}

// Secret is a write-only value: an API key or a header value. The zero
// Secret is none. A Secret never prints its value: fmt shows "true" for a
// secret that is set or kept, and the value sits behind a pointer, so a
// Secret nested in another value prints as an address. It encodes as its
// value only, in JSON and TOML, so a Store can save it; Gateway.Config
// returns every secret as Kept. Two set secrets compare equal only when one
// is a copy of the other.
type Secret struct {
	value *string
	kept  bool
}

// Set returns a Secret that holds value. Set("") is none.
func Set(value string) Secret {
	if value == "" {
		return Secret{}
	}
	return Secret{value: &value}
}

// reveal returns the value; "" for none or Kept.
func (s Secret) reveal() string {
	if s.value == nil {
		return ""
	}
	return *s.value
}

// Kept is the mark true in place of a secret. In a read it says a secret is
// stored. In Gateway.Apply it says keep the stored one. It encodes as true,
// in JSON and in TOML.
var Kept = Secret{kept: true}

// IsZero reports whether s is none.
func (s Secret) IsZero() bool { return s == Secret{} }

// String returns "true" for a secret that is set or kept, and "" for none, so
// a secret in a formatted value never shows.
func (s Secret) String() string {
	if s.IsZero() {
		return ""
	}
	return "true"
}

// GoString keeps %#v from showing the value.
func (s Secret) GoString() string {
	switch {
	case s.kept:
		return "gateway.Kept"
	case s.IsZero():
		return "gateway.Secret{}"
	}
	return `gateway.Set("...")`
}

// MarshalJSON encodes Kept as true and a set secret as its value.
func (s Secret) MarshalJSON() ([]byte, error) { return json.Marshal(s.encoded()) }

// UnmarshalJSON takes a string, or true for Kept.
func (s *Secret) UnmarshalJSON(data []byte) error {
	var v any
	if err := json.Unmarshal(data, &v); err != nil {
		return err
	}
	return s.UnmarshalTOML(v)
}

// UnmarshalTOML takes a string, or true for Kept.
func (s *Secret) UnmarshalTOML(v any) error {
	switch v := v.(type) {
	case string:
		*s = Set(v)
	case bool:
		if !v {
			return errors.New("a secret is a string, or true to keep the stored one; false is neither")
		}
		*s = Kept
	case nil:
		*s = Secret{}
	default:
		return fmt.Errorf("a secret is a string, or true to keep the stored one, not %T", v)
	}
	return nil
}

// encoded is the value s encodes as: true, its value, or nil for none.
func (s Secret) encoded() any {
	switch {
	case s.kept:
		return true
	case s.IsZero():
		return nil
	}
	return s.reveal()
}

// FieldError is a document that breaks a rule. Field names the bad field as
// config.toml spells it, such as "routing[1]" or "providers.gateway.base_url".
type FieldError struct{ Field, Message string }

// Error returns the message, which names the field.
func (e *FieldError) Error() string { return e.Message }

// hostFields are the keys of config.toml that belong to the brout serve
// process, not to the document.
var hostKeys = []string{"listen", "log"}

// tomlFile is config.toml as brout reads it: the document and the host fields.
type tomlFile struct {
	Listen         *string
	Routing        []string
	AttemptTimeout *string `toml:"attempt_timeout"`
	Providers      map[string]struct {
		Protocol   string
		APIKey     Secret            `toml:"api_key"`
		APIKeyEnv  string            `toml:"api_key_env"`
		BaseURL    string            `toml:"base_url"`
		Headers    map[string]Secret // header name to value
		HeadersEnv map[string]string `toml:"headers_env"` // header name to environment variable
	}
	Log *struct {
		Enabled *bool
		Dir     string
	}
}

// ParseTOML reads a document from config.toml's text. A field brout does
// not know is an error. The host fields, listen and [log], are not part of
// the document: ParseTOML checks their types and names those present in
// hostFields. ParseTOML checks the text, not the rules, which Gateway.Apply
// checks. A secret may be true, for Kept.
func ParseTOML(data []byte) (doc Config, hostFields []string, err error) {
	var f tomlFile
	md, err := toml.Decode(string(data), &f)
	if err != nil {
		return Config{}, nil, err
	}
	if undecoded := md.Undecoded(); len(undecoded) > 0 {
		keys := make([]string, len(undecoded))
		for i, k := range undecoded {
			keys[i] = k.String()
		}
		return Config{}, nil, &FieldError{Field: keys[0], Message: "unknown field " + strings.Join(keys, ", ")}
	}
	for _, k := range hostKeys {
		if md.IsDefined(k) {
			hostFields = append(hostFields, k)
		}
	}

	doc.Routing = f.Routing
	if f.AttemptTimeout != nil {
		d, err := time.ParseDuration(*f.AttemptTimeout)
		if err != nil || d <= 0 {
			return Config{}, nil, &FieldError{Field: "attempt_timeout", Message: fmt.Sprintf("attempt_timeout %q is not a positive duration such as \"4s\"", *f.AttemptTimeout)}
		}
		doc.AttemptTimeout = Duration(d)
	}
	if f.Providers != nil {
		doc.Providers = map[string]Provider{}
	}
	for name, p := range f.Providers {
		doc.Providers[name] = Provider{
			Protocol:   Protocol(p.Protocol),
			BaseURL:    p.BaseURL,
			APIKey:     p.APIKey,
			APIKeyEnv:  p.APIKeyEnv,
			Headers:    p.Headers,
			HeadersEnv: p.HeadersEnv,
		}
	}
	return doc, hostFields, nil
}

// TOML returns c as config.toml text, with no host fields. ParseTOML reads it
// back as c. Kept encodes as true, and a set secret as its value, so the text
// holds every secret c holds.
func (c Config) TOML() []byte {
	type provider struct {
		Protocol   string            `toml:"protocol,omitempty"`
		BaseURL    string            `toml:"base_url,omitempty"`
		APIKey     any               `toml:"api_key,omitempty"`
		APIKeyEnv  string            `toml:"api_key_env,omitempty"`
		Headers    map[string]any    `toml:"headers,omitempty"`
		HeadersEnv map[string]string `toml:"headers_env,omitempty"`
	}
	var f struct {
		Routing        []string            `toml:"routing,omitempty"`
		AttemptTimeout string              `toml:"attempt_timeout,omitempty"`
		Providers      map[string]provider `toml:"providers,omitempty"`
	}
	f.Routing = c.Routing
	if c.AttemptTimeout != 0 {
		f.AttemptTimeout = time.Duration(c.AttemptTimeout).String()
	}
	if len(c.Providers) > 0 {
		f.Providers = map[string]provider{}
	}
	for name, p := range c.Providers {
		tp := provider{Protocol: string(p.Protocol), BaseURL: p.BaseURL, APIKey: p.APIKey.encoded(), APIKeyEnv: p.APIKeyEnv, HeadersEnv: p.HeadersEnv}
		if len(p.Headers) > 0 {
			tp.Headers = map[string]any{}
		}
		for h, v := range p.Headers {
			if tp.Headers[h] = v.encoded(); tp.Headers[h] == nil {
				tp.Headers[h] = ""
			}
		}
		f.Providers[name] = tp
	}
	var buf bytes.Buffer
	enc := toml.NewEncoder(&buf)
	enc.Indent = ""
	if err := enc.Encode(f); err != nil {
		panic(fmt.Sprintf("gateway: encoding a document as TOML: %v", err)) // the struct above always encodes
	}
	return buf.Bytes()
}
