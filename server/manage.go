package server

import (
	"bytes"
	"encoding/json"
	"errors"
	"fmt"
	"io"
	"mime"
	"net"
	"net/http"
	"net/netip"
	"strings"

	"github.com/victorarias/brout/decision"
	"github.com/victorarias/brout/gateway"
)

// The management API: read, apply, test and reload the gateway's document
// (Options.Manage). None of it is written to the request log.

// manage registers the management routes on the mux, each behind local.
func (s *Server) manage() {
	s.mux.Handle("GET /v1/config", local(s.getConfig))
	s.mux.Handle("PUT /v1/config", local(s.putConfig))
	s.mux.Handle("POST /v1/config/test", local(s.testModel))
	s.mux.Handle("POST /v1/config/reload", local(s.reload))
}

// local answers a request only when it comes from a program on this machine
// that is not a web page (D6, F9): the connection arrived on a loopback
// address, which keeps out other machines; the Host header names a loopback
// address or localhost, which keeps out a page that rebinds its own name to
// 127.0.0.1; and a request other than GET says Content-Type:
// application/json, which a page cannot send to another origin without asking
// first, while it can post an empty form to any address. Any other request
// answers 403 forbidden, naming the check.
func local(h http.HandlerFunc) http.Handler {
	return http.HandlerFunc(func(w http.ResponseWriter, r *http.Request) {
		addr, _ := r.Context().Value(http.LocalAddrContextKey).(net.Addr)
		if addr == nil || !loopback(addr.String()) {
			at := "an unknown address"
			if addr != nil {
				at = addr.String()
			}
			forbidden(w, fmt.Sprintf("the management API answers connections to a loopback address; this one arrived on %s", at))
			return
		}
		if !loopbackHost(r.Host) {
			forbidden(w, fmt.Sprintf("the management API answers requests whose Host is a loopback address or localhost; this one names %q", r.Host))
			return
		}
		if r.Method != http.MethodGet && r.Method != http.MethodHead {
			if mt, _, _ := mime.ParseMediaType(r.Header.Get("Content-Type")); mt != "application/json" {
				forbidden(w, fmt.Sprintf("a management request other than GET must say Content-Type: application/json; this one says %q", r.Header.Get("Content-Type")))
				return
			}
		}
		h(w, r)
	})
}

// loopback reports whether addr, an "ip:port", is a loopback address.
func loopback(addr string) bool {
	ap, err := netip.ParseAddrPort(addr)
	return err == nil && ap.Addr().Unmap().IsLoopback()
}

// loopbackHost reports whether host, a Host header with or without a port,
// names localhost or a loopback address.
func loopbackHost(host string) bool {
	if h, _, err := net.SplitHostPort(host); err == nil {
		host = h
	}
	host = strings.TrimSuffix(strings.TrimPrefix(host, "["), "]")
	if strings.EqualFold(host, "localhost") {
		return true
	}
	ip, err := netip.ParseAddr(host)
	return err == nil && ip.Unmap().IsLoopback()
}

func (s *Server) getConfig(w http.ResponseWriter, r *http.Request) {
	writeJSON(w, http.StatusOK, s.opts.Manage.Config())
}

func (s *Server) putConfig(w http.ResponseWriter, r *http.Request) {
	var doc gateway.Config
	if !readJSON(w, r, &doc) {
		return
	}
	if err := s.opts.Manage.Apply(doc); err != nil {
		if ferr, ok := errors.AsType[*gateway.FieldError](err); ok {
			invalidConfig(w, ferr.Field, ferr.Message)
			return
		}
		manageError(w, http.StatusInternalServerError, "internal", "", fmt.Sprintf("saving the config: %v", err))
		return
	}
	writeJSON(w, http.StatusOK, s.opts.Manage.Config())
}

// testResult is the answer to POST /v1/config/test: the one attempt.
type testResult struct {
	Model      string `json:"model"`
	Status     int    `json:"status"` // the provider's status; 0 when it sent no response
	Error      string `json:"error,omitempty"`
	DurationMS int64  `json:"duration_ms"`
}

func (s *Server) testModel(w http.ResponseWriter, r *http.Request) {
	var req struct {
		Model string `json:"model"`
	}
	if !readJSON(w, r, &req) {
		return
	}
	a := s.opts.Manage.Test(r.Context(), req.Model)
	writeJSON(w, http.StatusOK, testResult{Model: req.Model, Status: a.Status, Error: a.Error, DurationMS: a.Duration.Milliseconds()})
}

func (s *Server) reload(w http.ResponseWriter, r *http.Request) {
	if err := s.opts.Manage.Reload(); err != nil {
		// A file that does not read or parse is a config the gateway refused
		// too, so every failure is invalid_config, with the field when known.
		if ferr, ok := errors.AsType[*gateway.FieldError](err); ok {
			invalidConfig(w, ferr.Field, ferr.Message)
		} else {
			invalidConfig(w, "", err.Error())
		}
		return
	}
	writeJSON(w, http.StatusOK, s.opts.Manage.Config())
}

// readJSON decodes the body into v, refusing fields v does not have, as
// config.toml refuses them. It answers the error and returns false when the
// body does not decode.
func readJSON(w http.ResponseWriter, r *http.Request, v any) bool {
	body, err := readBody(r)
	if err != nil {
		derr, _ := errors.AsType[*decision.Error](err) // readBody's errors are all *decision.Error
		manageError(w, derr.Status, derr.Type, "", derr.Message)
		return false
	}
	// null decodes into any value with no error, so check for an object
	// first: a body that is not one would apply as an empty document.
	if b := bytes.TrimSpace(body); len(b) == 0 || b[0] != '{' {
		manageError(w, http.StatusUnprocessableEntity, "invalid_request", "", "the body must be one JSON object")
		return false
	}
	dec := json.NewDecoder(bytes.NewReader(body))
	dec.DisallowUnknownFields()
	if err := dec.Decode(v); err != nil {
		manageError(w, http.StatusUnprocessableEntity, "invalid_request", "", fmt.Sprintf("the body is not a valid document: %v", err))
		return false
	}
	if _, err := dec.Token(); err != io.EOF {
		manageError(w, http.StatusUnprocessableEntity, "invalid_request", "", "the body has more after the document; it must be one JSON object")
		return false
	}
	return true
}

func forbidden(w http.ResponseWriter, message string) {
	manageError(w, http.StatusForbidden, "forbidden", "", message)
}

func invalidConfig(w http.ResponseWriter, field, message string) {
	manageError(w, http.StatusUnprocessableEntity, "invalid_config", field, message)
}

// manageError answers brout's error body. field, when set, names the bad
// field of the document as config.toml spells it, such as "routing[1]".
func manageError(w http.ResponseWriter, status int, typ, field, message string) {
	type detail struct {
		ErrorType string `json:"error_type"`
		Field     string `json:"field,omitempty"`
		Message   string `json:"message"`
	}
	writeJSON(w, status, struct {
		Detail detail `json:"detail"`
	}{detail{typ, field, message}})
}

func writeJSON(w http.ResponseWriter, status int, v any) {
	body, err := decision.Encode(v)
	if err != nil {
		status, body = http.StatusInternalServerError, []byte(`{"detail":{"error_type":"internal","message":"encoding the answer"}}`)
	}
	w.Header().Set("Content-Type", "application/json")
	w.WriteHeader(status)
	w.Write(body)
}
