// Package decision holds brout's System One request and response types.
//
// A request is parsed once, with Parse, into these types, and every provider
// adapter works from them. Router.Decide takes a Request and returns a
// Response or a *Error.
//
// To ask one question, build the Request directly:
//
//	req := decision.Request{
//		State: json.RawMessage(`"I was charged twice."`),
//		Questions: map[string]decision.Question{
//			"billing": {Type: decision.Noul, Instructions: json.RawMessage(`"Is this about billing?"`)},
//		},
//	}
//
// Model is empty for an auto request. Answers come back in Response.Answers,
// by question name.
package decision

import (
	"bytes"
	"encoding/json"
	"fmt"
	"net/http"
	"slices"
)

// Type is the type of a question and of its answer.
type Type string

const (
	Noul   Type = "noul"   // answered with a probability, Answer.Noul
	Choice Type = "choice" // answered with one option's name, Answer.Choice
	Score  Type = "score"  // answered with a level, Answer.Score
)

// Request is a parsed System One request.
type Request struct {
	Model     string          // "" for an auto request, otherwise what the caller sent
	State     json.RawMessage // sent on byte for byte
	Questions map[string]Question
}

// Question is one named question of a request.
type Question struct {
	Type         Type
	Instructions json.RawMessage            // absent, string, object or array
	TrueFalse    map[string]json.RawMessage // noul: "true" and "false" descriptions, or nil
	Choices      []Option                   // choice: in body order
	Levels       []json.RawMessage          // score: the index is the level
}

// Option is one choice of a choice question.
type Option struct {
	Name        string
	Description json.RawMessage // string, object, array or null
}

// Response is a System One answer.
type Response struct {
	Model   string            `json:"model"` // the model id that answered, such as "typesafe/jev-1.13.0"
	Answers map[string]Answer `json:"answers"`
	Usage   Usage             `json:"usage"`
}

// Usage is the tokens a call used.
type Usage struct {
	InputTokens  int `json:"input_tokens"`
	OutputTokens int `json:"output_tokens"`
}

// Answer is the answer to one question.
type Answer struct {
	Type          Type                       `json:"type"`
	Noul          *float64                   `json:"noul,omitempty"`
	Choice        *string                    `json:"choice,omitempty"`
	Score         *float64                   `json:"score,omitempty"`
	Confidence    *float64                   `json:"confidence,omitempty"`
	Legend        map[string]json.RawMessage `json:"legend,omitempty"`
	Probabilities map[string]float64         `json:"probabilities,omitempty"`
}

// Unanswered returns why res does not answer every question of req with the
// question's type, or "" when it does.
func (res Response) Unanswered(req Request) string {
	names := make([]string, 0, len(req.Questions))
	for name := range req.Questions {
		names = append(names, name)
	}
	slices.Sort(names)
	for _, name := range names {
		q := req.Questions[name]
		a, ok := res.Answers[name]
		switch {
		case !ok:
			return fmt.Sprintf("no answer for question %q", name)
		case a.Type != q.Type:
			return fmt.Sprintf("the answer for %s question %q has type %q", q.Type, name, a.Type)
		case q.Type == Noul && a.Noul == nil, q.Type == Choice && a.Choice == nil, q.Type == Score && a.Score == nil:
			return fmt.Sprintf("the answer for %s question %q has no %s value", q.Type, name, q.Type)
		}
	}
	return ""
}

// Error is an error brout returns to its caller, in the shape
// {"detail": {"error_type": ..., "message": ...}}.
type Error struct {
	Status  int
	Type    string
	Message string
}

// Error returns the error type and message.
func (e *Error) Error() string { return e.Type + ": " + e.Message }

// MarshalJSON encodes the error in brout's error shape.
func (e *Error) MarshalJSON() ([]byte, error) {
	type detail struct {
		ErrorType string `json:"error_type"`
		Message   string `json:"message"`
	}
	return Encode(struct {
		Detail detail `json:"detail"`
	}{detail{e.Type, e.Message}})
}

// Encode is json.Marshal without HTML escaping, so messages keep their < and >.
func Encode(v any) ([]byte, error) {
	var b bytes.Buffer
	enc := json.NewEncoder(&b)
	enc.SetEscapeHTML(false)
	if err := enc.Encode(v); err != nil {
		return nil, err
	}
	return bytes.TrimSuffix(b.Bytes(), []byte("\n")), nil
}

func invalid(format string, args ...any) *Error {
	return &Error{http.StatusUnprocessableEntity, "invalid_request", fmt.Sprintf(format, args...)}
}

func unsupported(format string, args ...any) *Error {
	return &Error{http.StatusUnprocessableEntity, "unsupported", fmt.Sprintf(format, args...)}
}

// MarshalJSON encodes the question in System One's wire form, keeping the
// choices in their order.
func (q Question) MarshalJSON() ([]byte, error) {
	var b bytes.Buffer
	b.WriteString(`{"type":`)
	t, _ := json.Marshal(q.Type)
	b.Write(t)
	if len(q.Instructions) > 0 {
		b.WriteString(`,"instructions":`)
		b.Write(q.Instructions)
	}
	switch q.Type {
	case Noul:
		if q.TrueFalse != nil {
			c, err := json.Marshal(q.TrueFalse)
			if err != nil {
				return nil, err
			}
			b.WriteString(`,"criteria":`)
			b.Write(c)
		}
	case Choice:
		b.WriteString(`,"criteria":{`)
		for i, o := range q.Choices {
			if i > 0 {
				b.WriteByte(',')
			}
			name, _ := json.Marshal(o.Name)
			b.Write(name)
			b.WriteByte(':')
			if len(o.Description) == 0 {
				b.WriteString("null")
			} else {
				b.Write(o.Description)
			}
		}
		b.WriteByte('}')
	case Score:
		c, err := json.Marshal(q.Levels)
		if err != nil {
			return nil, err
		}
		b.WriteString(`,"criteria":`)
		b.Write(c)
	}
	b.WriteByte('}')
	return b.Bytes(), nil
}
