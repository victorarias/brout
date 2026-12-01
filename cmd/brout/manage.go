package main

import (
	"bytes"
	"context"
	"encoding/json"
	"errors"
	"flag"
	"fmt"
	"io"
	"net"
	"net/http"
	"net/netip"
	"strings"

	"github.com/victorarias/brout/internal/config"
)

// reload asks the running brout serve to read its config file again, so a
// hand edit applies with no restart.
func reload(ctx context.Context, args []string, stdout, stderr io.Writer) error {
	fs := flag.NewFlagSet("reload", flag.ContinueOnError)
	fs.SetOutput(stderr)
	configPath := fs.String("config", config.DefaultPath(), "path to config.toml")
	url := fs.String("url", "", "the running brout (default: the config's listen)")
	positional, err := parseArgs(fs, args)
	if err != nil {
		return err
	}
	if len(positional) > 0 {
		return errors.New("usage: brout reload [--config path] [--url http://host:port]")
	}
	var doc struct{ Routing []string }
	base, err := manage(ctx, *configPath, *url, "/v1/config/reload", nil, &doc)
	if err != nil {
		return err
	}
	routing := "the routing list is empty"
	if len(doc.Routing) > 0 {
		routing = "routing " + strings.Join(doc.Routing, ", ")
	}
	fmt.Fprintf(stdout, "brout at %s reloaded its config; %s\n", base, routing)
	return nil
}

// testModel asks the running brout serve to send one small question to one model,
// and fails when the model does not answer.
func testModel(ctx context.Context, args []string, stdout, stderr io.Writer) error {
	fs := flag.NewFlagSet("test", flag.ContinueOnError)
	fs.SetOutput(stderr)
	configPath := fs.String("config", config.DefaultPath(), "path to config.toml")
	url := fs.String("url", "", "the running brout (default: the config's listen)")
	models, err := parseArgs(fs, args)
	if err != nil {
		return err
	}
	if len(models) != 1 {
		return errors.New("usage: brout test <model id>, such as brout test typesafe/jev-latest")
	}
	body, _ := json.Marshal(map[string]string{"model": models[0]})
	var a struct {
		Model      string
		Status     int
		Error      string
		DurationMS int64 `json:"duration_ms"`
	}
	if _, err := manage(ctx, *configPath, *url, "/v1/config/test", body, &a); err != nil {
		return err
	}
	if a.Error != "" {
		return errors.New(a.Error) // it names the model, and the status when there was one
	}
	fmt.Fprintf(stdout, "%s answered in %dms\n", a.Model, a.DurationMS)
	return nil
}

// manage POSTs body, JSON or nil, to path on the running brout serve and
// decodes its answer into out. The server is url, or the listen of the
// config at configPath. It returns the server's address, and an error with
// the server's message when it refuses.
func manage(ctx context.Context, configPath, url, path string, body []byte, out any) (string, error) {
	if url == "" {
		cfg, err := config.LoadClient(configPath)
		if err != nil {
			return "", err
		}
		url = listenURL(cfg.Listen)
	}
	req, err := http.NewRequestWithContext(ctx, http.MethodPost, url+path, bytes.NewReader(body))
	if err != nil {
		return "", err
	}
	req.Header.Set("Content-Type", "application/json") // the management API refuses a POST without it
	resp, err := http.DefaultClient.Do(req)
	if err != nil {
		return "", fmt.Errorf("the running brout serve at %s did not answer: %w", url, err)
	}
	defer resp.Body.Close()
	raw, err := io.ReadAll(resp.Body)
	if err != nil {
		return "", err
	}
	if resp.StatusCode != http.StatusOK {
		var e struct {
			Detail *struct{ Message string }
		}
		if json.Unmarshal(raw, &e) == nil && e.Detail != nil {
			return "", fmt.Errorf("brout at %s answered %d: %s", url, resp.StatusCode, e.Detail.Message)
		}
		return "", fmt.Errorf("brout at %s answered %d: %s", url, resp.StatusCode, bytes.TrimSpace(raw))
	}
	if err := json.Unmarshal(raw, out); err != nil {
		return "", fmt.Errorf("brout at %s answered with a body brout cannot read: %w", url, err)
	}
	return url, nil
}

// listenURL is the URL a client command calls for the config's listen. A
// listen on every address, such as "0.0.0.0:7979" or ":7979", is called on
// 127.0.0.1, because the management API answers only a Host that names
// loopback.
func listenURL(listen string) string {
	host, port, err := net.SplitHostPort(listen)
	if err != nil {
		return "http://" + listen
	}
	if ip, err := netip.ParseAddr(host); host == "" || err == nil && ip.IsUnspecified() {
		host = "127.0.0.1"
	}
	return "http://" + net.JoinHostPort(host, port)
}
