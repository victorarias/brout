// Package provider defines what brout needs from an upstream decision-model API.
package provider

import (
	"context"
	"fmt"
	"net/http"
	"slices"
	"unicode/utf8"

	"github.com/victorarias/brout/decision"
)

// Provider is one upstream API, such as typesafe or subq. Build one with
// systemone.New or openai.New, and hand a map of them, keyed by provider name,
// to router.New.
type Provider interface {
	// Limits returns the request limits the router checks before it calls
	// the provider.
	Limits() Limits
	// Decide sends req to the provider's model, the part of the model id
	// after "<provider>/". A failed call returns an *Error.
	Decide(ctx context.Context, model string, req decision.Request) (decision.Response, error)
}

// Limits are the request limits a provider documents (F3). A router skips a
// model whose provider's limits reject the request.
type Limits struct {
	Questions, ChoiceOptions, ScoreLevels Range // a zero Range is unknown and unchecked
	NameLength                            int   // most characters in a question name; zero is unchecked
}

// Range is an inclusive count range. The zero Range means unknown, and a
// Max of zero means no upper bound.
type Range struct{ Min, Max int }

// Check returns why modelID cannot take req, or "" when it can. The message
// is what brout sends its caller, so it names modelID.
func (l Limits) Check(modelID string, req decision.Request) string {
	if msg := l.Questions.check(modelID, "questions", "the request has", len(req.Questions)); msg != "" {
		return msg
	}
	names := make([]string, 0, len(req.Questions))
	for name := range req.Questions {
		names = append(names, name)
	}
	slices.Sort(names)
	for _, name := range names {
		if n := utf8.RuneCountInString(name); l.NameLength > 0 && n > l.NameLength {
			return fmt.Sprintf("%s accepts question names of at most %d characters; question %q has %d", modelID, l.NameLength, name, n)
		}
		q := req.Questions[name]
		var msg string
		switch q.Type {
		case decision.Choice:
			msg = l.ChoiceOptions.check(modelID, "choice options", fmt.Sprintf("question %q has", name), len(q.Choices))
		case decision.Score:
			msg = l.ScoreLevels.check(modelID, "score levels", fmt.Sprintf("question %q has", name), len(q.Levels))
		}
		if msg != "" {
			return msg
		}
	}
	return ""
}

func (r Range) check(modelID, what, subject string, n int) string {
	switch {
	case r == Range{}:
		return ""
	case n < r.Min:
		return fmt.Sprintf("%s needs at least %d %s; %s %d", modelID, r.Min, what, subject, n)
	case r.Max > 0 && n > r.Max:
		return fmt.Sprintf("%s accepts at most %d %s; %s %d", modelID, r.Max, what, subject, n)
	}
	return ""
}

// Error is a failed call to a provider. An adapter's Decide returns one, and
// the router turns it into a *decision.Error.
type Error struct {
	Unavailable bool   // D8: true sends an auto request on to the next model
	Status      int    // the provider's HTTP status; 0 for a transport error or timeout
	Message     string // names the model and quotes what the provider said
}

// Error returns the message.
func (e *Error) Error() string { return e.Message }

// Unavailable reports whether a provider status sends an auto request on to
// the next model (D8): 401, 402, 403, 429, 529 and any 5xx. Every other 4xx is a rejection: a caller bug that a
// second provider would hide. 401 and 403 mean brout's key is wrong.
func Unavailable(status int) bool {
	switch status {
	case http.StatusUnauthorized, http.StatusPaymentRequired, http.StatusForbidden, http.StatusTooManyRequests, 529:
		return true
	}
	return status >= 500
}
