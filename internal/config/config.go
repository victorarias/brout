// Package config reads the host fields of brout's config.toml, listen and
// [log], which belong to the brout serve process. The document, the providers
// and routing, belongs to package gateway.
package config

import (
	"errors"
	"fmt"
	"io/fs"
	"os"
	"path/filepath"
	"strings"

	"github.com/BurntSushi/toml"

	"github.com/victorarias/brout/gateway"
)

const DefaultListen = "127.0.0.1:7979"

type Log struct {
	Enabled bool
	Dir     string
}

// Sample is a config to copy, printed when none exists.
const Sample = `listen = "127.0.0.1:7979"
routing = ["typesafe/jev-latest"]
# attempt_timeout = "4s"

[providers.typesafe]
api_key_env = "TYPESAFE_API_KEY"       # or api_key = "..."; brout run by launchd needs api_key
# base_url = "https://api.typesafe.ai"

# [providers.subq]
# api_key = "..."

# [providers.openai]
# api_key_env = "OPENAI_API_KEY"

[log]
enabled = true
# dir = "~/.local/state/brout/logs"
`

// DefaultPath is $XDG_CONFIG_HOME/brout/config.toml, or
// ~/.config/brout/config.toml.
func DefaultPath() string {
	return filepath.Join(xdg("XDG_CONFIG_HOME", ".config"), "brout", "config.toml")
}

// Client is the host fields: what serve needs beside the document, and what
// brout's client commands, logs and replay, need from the config.
type Client struct {
	Listen string
	Log    Log
}

// LoadClient reads the host fields of the config at path, with their
// defaults. It checks the whole file's text, as gateway.ParseTOML does, but
// resolves no keys, so the client commands work in a shell that lacks
// serve's api_key_env variables. Every error names path.
func LoadClient(path string) (Client, error) {
	data, err := os.ReadFile(path)
	if errors.Is(err, fs.ErrNotExist) {
		return Client{}, fmt.Errorf("no config at %s; create it, for example:\n\n%s", path, Sample)
	}
	if err != nil {
		return Client{}, fmt.Errorf("%s: %w", path, err)
	}
	if _, _, err := gateway.ParseTOML(data); err != nil {
		return Client{}, fmt.Errorf("%s: %w", path, err)
	}
	var host struct {
		Listen *string
		Log    struct {
			Enabled *bool
			Dir     string
		}
	}
	if _, err := toml.Decode(string(data), &host); err != nil {
		return Client{}, fmt.Errorf("%s: %w", path, err)
	}

	cfg := Client{
		Listen: DefaultListen,
		Log:    Log{Enabled: true, Dir: filepath.Join(xdg("XDG_STATE_HOME", ".local/state"), "brout", "logs")},
	}
	if host.Listen != nil {
		cfg.Listen = *host.Listen
	}
	if host.Log.Enabled != nil {
		cfg.Log.Enabled = *host.Log.Enabled
	}
	if host.Log.Dir != "" {
		cfg.Log.Dir = expandHome(host.Log.Dir)
	}
	return cfg, nil
}

func xdg(env, fallback string) string {
	if dir := os.Getenv(env); dir != "" {
		return dir
	}
	home, _ := os.UserHomeDir()
	return filepath.Join(home, fallback)
}

func expandHome(path string) string {
	if rest, ok := strings.CutPrefix(path, "~/"); ok {
		home, _ := os.UserHomeDir()
		return filepath.Join(home, rest)
	}
	return path
}
