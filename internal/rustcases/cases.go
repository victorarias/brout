package main

import (
	"bytes"
	"compress/gzip"
	"fmt"
	"math/rand/v2"
	"strings"

	"github.com/klauspost/compress/zstd"
)

const casesConfig = "routing = [\"ts/jev-latest\", \"oa/gpt-6-luna\"]\n" +
	"[providers.ts]\nprotocol = \"systemone\"\nbase_url = \"http://upstream/\"\napi_key = \"key-ts\"\nheaders = { x-team = \" team \" }\n" +
	"[providers.oa]\nprotocol = \"openai\"\nbase_url = \"http://upstream/gw\"\nheaders = { x-api-key = \"key-oa\" }\n" +
	"[providers.subq]\nbase_url = \"http://upstream/subq\"\napi_key = \"key-subq\"\n"

const questionsBody = `{"positive": {"type": "noul", "instructions": "Is the user happy?"}, "topic": {"type": "choice", "instructions": "Topic?", "criteria": {"praise": "praising", "complaint": null}}, "stars": {"type": "score", "instructions": "How satisfied?", "criteria": ["not", "somewhat", "very"]}}`

// What TypeSafe and OpenAI answered live on 2026-10-25 to questionsBody about
// this state; the tests of server and provider/openai hold the same recordings.
const (
	recordedState    = `"The user wrote: I love this product, it works great!"`
	recordedTypeSafe = `{"model":"jev-1.14.0","answers":{"positive":{"type":"noul","noul":0.98},"topic":{"type":"choice","choice":"praise","confidence":1.0,"probabilities":{"praise":1.0,"complaint":0.0}},"stars":{"type":"score","score":2.0,"confidence":1.0,"legend":{"0":"not","1":"somewhat","2":"very"},"probabilities":{"0":0.0,"1":0.0,"2":1.0}}},"usage":{"input_tokens":360,"output_tokens":64}}`
	recordedOpenAI   = `{"model":"gpt-6-luna","answers":[{"type":"predicate","name":"positive","probability":1.0},{"type":"choice","name":"topic","choice":"praise","probabilities":[{"value":"praise","probability":1.0},{"value":"complaint","probability":0.0}],"confidence":1.0},{"type":"score","name":"stars","score":2.0,"probabilities":[{"value":0,"label":"0","probability":0.0},{"value":1,"label":"1","probability":0.0},{"value":2,"label":"2","probability":1.0}],"confidence":1.0}],"usage":{"input_tokens":380,"input_tokens_details":{"cached_tokens":0,"cache_write_tokens":0},"output_tokens":0,"output_tokens_details":{"reasoning_tokens":0},"total_tokens":380}}`
)

func decisionBody(model, state, questions string) string {
	return fmt.Sprintf(`{"model": %q, "state": %s, "questions": %s}`, model, state, questions)
}

func exchangeCases() []exchange {
	var cases []exchange
	add := func(name, method, target string, headers [][2]string, body string, up answer) {
		cases = append(cases, exchange{Name: name, Method: method, Target: target, Headers: headers, Body: text(body), Upstream: up})
	}
	ok := answer{Status: 200, Body: text(recordedTypeSafe)}
	okOpenAI := answer{Status: 200, Body: text(recordedOpenAI)}
	post := func(name, body string, up answer) { add(name, "POST", "/v1/systemone", nil, body, up) }

	post("recorded TypeSafe", decisionBody("ts/jev-latest", recordedState, questionsBody), ok)
	post("recorded OpenAI", decisionBody("oa/gpt-6-luna", recordedState, questionsBody), okOpenAI)
	post("recorded OpenAI, object state", decisionBody("oa/gpt-6-luna", "{ \"review\": \"<b>&\u2028\\u2028\", \"n\": 1.50 }", questionsBody), okOpenAI)

	// Requests brout reads or refuses.
	for i, body := range []string{
		"", " ", "null", "[1]", "3", "\"x\"", "true", "{", "{}", "nul", "nulx", "tru", "{\"a\"", "{\"a\" 1}", "{\"a\":}", "{\"a\":1,}", "{\"a\":1 \"b\"}", "{'a':1}", "{\"a\":01}",
		"{\"a\":1.}", "{\"a\":-}", "{\"a\":1e}", "{\"a\":\"\\x\"}", `{"a":"\u12"}`, `{"a":"\u12g4"}`, "{\"a\":\"\n\"}", "{\"a\":\"\\", "{\"a\":[1,]}", "{\"a\":[1 2]}", "{\"a\":[}", "{} x", "{}{}", "\xff", "é", "\x00",
		`{"model": 3, "state": "x", "questions": {}}`, `{"model": null, "state": "x", "questions": {}}`, `{"model": "auto", "state": "x", "questions": {}}`,
		`{"state": null, "questions": {}}`, `{"state": true, "questions": {}}`, `{"state": "x"}`, `{"state": "x", "questions": null}`, `{"state": "x", "questions": [1]}`, `{"state": "x", "questions": "q"}`,
		`{"State": "x", "questions": {}}`, `{"state": "x", "questions": {}, "z": 1, "b\"<": 2}`, `{"state": "x", "questions": {}, "assets": 1, "images": 2}`, `{"state": "x", "state": ["y"], "questions": {}}`,
		`{"state": "x", "questions": {"a": null}}`, `{"state": "x", "questions": {"a": 1}}`, `{"state": "x", "questions": {"a": {}}}`, `{"state": "x", "questions": {"a": {"type": null}}}`, `{"state": "x", "questions": {"a": {"type": 1}}}`,
		`{"state": "x", "questions": {"é\n<": {"type": "box"}}}`, `{"state": "x", "questions": {"a": {"type": "noul", "criteria": []}}}`, `{"state": "x", "questions": {"a": {"type": "noul", "criteria": {"true": null}}}}`,
		`{"state": "x", "questions": {"a": {"type": "choice", "criteria": []}}}`, `{"state": "x", "questions": {"a": {"type": "choice", "criteria": null}}}`, `{"state": "x", "questions": {"a": {"type": "choice", "criteria": {}}}}`,
		`{"state": "x", "questions": {"a": {"type": "score"}}}`, `{"state": "x", "questions": {"a": {"type": "score", "criteria": {}}}}`, `{"state": "x", "questions": {"a": {"type": "score", "criteria": []}}}`,
		`{"model": "", "state": "x", "questions": {}}`, `{"model": "jev<latest>", "state": "x", "questions": {}}`, `{"model": "ts/", "state": "x", "questions": {}}`, `{"model": "/m", "state": "x", "questions": {}}`, `{"model": "no\u0007/m", "state": "x", "questions": {}}`,
		"{\"model\": \"\xff\", \"state\": \"x\", \"questions\": {}}", `{"model": "\ud800", "state": "x", "questions": {}}`,
		strings.Repeat("[", 10001), "{\"state\": " + strings.Repeat("[", 9999) + strings.Repeat("]", 9999) + ", \"questions\": {}}",
	} {
		post(fmt.Sprintf("request %d", i), body, ok)
	}

	// What reaches a provider: escapes, spaces, order and text of every part.
	odd := `{"b<": {"type": "noul", "instructions": {"ask" : "<&>\u2028\u00e9\/", "n": 1.0e+2}, "criteria": {"true": " yes ", "false": ["\u0001", 2]}}, "a": {"type": "choice", "criteria": {"z<": "&", "a": null, "m": {"k": [ ] }, "z<": 1}}, "c": {"type": "score", "instructions": null, "criteria": [null, "", 3, {"x": "\ud83d\ude00"}]}}`
	for _, model := range []string{"ts/m", "oa/m"} {
		for i, state := range []string{`"a\/<\u2028\u00e9\u0000"`, ` [ 1 , "<" ] `, "{ \"k\" : \"\u2028\u2029\x7f\" , \"k\" : 2 }", "\"\xff\xc3\"", `"\ud800 \udc00\ud83d\ude00"`} {
			post(fmt.Sprintf("sent by %s, state %d", model, i), decisionBody(model, state, odd), ok)
		}
	}

	// Answers brout reads or refuses, of each kind.
	small := `{"a": {"type": "noul", "instructions": "?"}}`
	one := func(rest string) string {
		return `{"model":"m","answers":{"a":{"type":"noul","noul":0.5}}` + rest + "}"
	}
	for i, body := range []string{
		"", " ", "null", "[]", "3", "{", "{}", one(""), one("") + " trailing", one("") + "{", one(`,"usage":null`), one(`,"usage":{"input_tokens":1.0}`), one(`,"usage":{"input_tokens":"1"}`), one(`,"usage":{"input_tokens":99999999999999999999}`), one(`,"usage":[]`),
		one(`,"model":3`), one(`,"MODEL":"upper","Usage":{"INPUT_tokens":7}`), one(`,"answers":{"b":{"type":"noul","noul":1}}`), one(`,"model":""`), one(`,"model":"<\u2028>"`), one(`,"model":null`),
		`{"answers":"nope"}`, `{"answers":["x"]}`, `{"answers":{"a":3}}`, `{"answers":{"a":null}}`, `{"answers":{"a":{"type":"noul"}}}`, `{"answers":{"a":{"type":"noul","noul":null}}}`, `{"answers":{"a":{"type":"noul","noul":"1"}}}`,
		`{"answers":{"a":{"type":"noul","noul":1e999}}}`, `{"answers":{"a":{"type":"noul","noul":1E-7}}}`, `{"answers":{"a":{"type":"noul","noul":-0.0}}}`, `{"answers":{"a":{"type":"noul","noul":123456789012345678901234567890}}}`, `{"answers":{"a/~b":{"type":3}}}`,
		`{"answers":{"a":{"type":"noul","noul":0.5,"legend":{"0":{"x" : "<"}},"probabilities":{"b":1,"a":0.1},"confidence":0,"choice":"c","score":2}}}`, `{"answers":{"a":{"type":"noul","noul":0.5,"legend":{},"probabilities":{}}}}`, `{"answers":{"a":{"type":"noul","noul":0.5,"probabilities":{"a":"b"}}}}`,
		`{"answers":{"a":{"type":"choice","choice":"x"}}}`, `{"answers":{"a":{"type":"noul","noul":0.5},"a":{"type":"noul"}}}`, `{"answers":{"a":{"type":"noul","noul":0.5,"probabilities":{"x":1},"probabilities":{"y":2}}}}`, `{"answers":{"a":{"type":"noul","noul":0.5}},"u\u017fage":{"input_to\u212aens":4}}`,
		`{"answers":{"a":{"type":"noul","noul":1,"noul":null}},"usage":{"input_tokens":1},"usage":{"output_tokens":2}}`, `{"answers":{"a":3},"model":4}`, `{"answers":{"a":{"type":"noul","noul":0.5,"legend":3}}}`, `{"answers":{"a":{"type":"noul","noul":1}},"answers":null}`, `{"answers":{"a":{"type":"noul","noul":1}},"USAGE":{"INPUT_tokens":"x"}}`, `{"answers":{"a":{"type":"noul","noul":0.5,"confidence":-1e-400}}}`, "{\"model\":\"\xff\",\"answers\":{\"a\":{\"type\":\"noul\",\"noul\":1}}}",
	} {
		post(fmt.Sprintf("systemone answer %d", i), decisionBody("ts/m", `"x"`, small), answer{Status: 200, Body: text(body)})
	}
	oa := func(answers string) string {
		return `{"model":"m","answers":[` + answers + `],"usage":{"input_tokens":1,"output_tokens":2}}`
	}
	for i, body := range []string{
		"", "null", "{}", "[]", oa(""), oa(`{"type":"predicate","name":"a","probability":0.5}`), oa(`{"type":"predicate","name":"a"}`), oa(`{"type":"refusal","name":"a"},{"type":"refusal","name":"b\""}`), oa(`{"type":"refusal"}`), oa(`{"type":"other","name":"a","probability":1}`),
		oa(`3`), oa(`null`), oa(`{"name":3}`), oa(`{"type":"predicate","name":"a","probability":"1"}`), oa(`{"type":"score","name":"a","score":1,"probabilities":[{"probability":"x"}]}`), oa(`{"type":"predicate","name":"a","probability":1},{"type":"predicate","name":"a","probability":0}`),
		oa(`{"type":"predicate","name":"a","probability":1},{"type":"choice","name":"b","choice":"x","probabilities":[{"value":3,"probability":1},{"value":"y"}]},{"type":"score","name":"c","score":1,"probabilities":null}`),
		`{"answers":{"a":1}}`, `{"answers":[{"type":"predicate","name":"a","probability":0.5}],"answers":[{"probability":0.7}]}`, `{"answers":[{"type":"predicate","name":"a","probability":0.5},{"type":"predicate","name":"b","probability":0.5}],"answers":[],"answers":[{"probability":0.7},{}]}`, `{"answers":[{"type":"predicate","name":"a","probability":1e400}]}`, `{"answers":[{"type":"predicate","name":"a","probability":1,"probabilities":[3]}]}`, `{"model":"m","answers":[{"type":"predicate","name":"a","probability":0.5}],"usage":{"input_tokens":"x"}}`,
	} {
		post(fmt.Sprintf("openai answer %d", i), decisionBody("oa/m", `"x"`, small), answer{Status: 200, Body: text(body)})
	}
	for _, model := range []string{"ts/m", "oa/m", "auto"} {
		for i, up := range []answer{
			{Status: 201, Body: text(recordedTypeSafe)}, {Status: 400, Body: text(` {"detail": "bad"} `)}, {Status: 400, Body: text(`{"DETAIL": {"error_type": "t", "message": "m<"}}`)}, {Status: 400, Body: text(`{"detail": {"error_type": "t"}}`)}, {Status: 400, Body: text(`{"detail": {"message": "m", "x": [1, 2]}}`)},
			{Status: 422, Body: text(`{"detail": [ {"loc" : ["<"] } ]}`)}, {Status: 422, Body: text(`{"detail": null}`)}, {Status: 422, Body: text(`{"detail": {"error_type": 3, "message": "m"}}`)}, {Status: 404, Body: text("  not JSON\n")}, {Status: 404}, {Status: 404, Body: text("\xff\xfe")},
			{Status: 400, Body: text(`{"error": {"message": "m", "code": "c"}}`)}, {Status: 400, Body: text(`{"error": {"message": "m", "code": null}}`)}, {Status: 400, Body: text(`{"error": {"message": "m", "code": 3}}`)}, {Status: 400, Body: text(`{"error": {"code": "c"}}`)}, {Status: 400, Body: text(`{"error": "text"}`)},
			{Status: 401, Body: text(`{"detail": "key"}`)}, {Status: 402}, {Status: 403}, {Status: 429}, {Status: 500, Body: text("oops")}, {Status: 529}, {Status: 599}, {Status: 304}, {Status: 204}, {Status: 0},
		} {
			post(fmt.Sprintf("%s refused %d", model, i), decisionBody(model, `"x"`, small), up)
		}
	}
	moved := func(status int, location string) answer {
		return answer{Status: status, Headers: map[string]string{"Location": location}, Body: text("moved")}
	}
	for _, model := range []string{"ts/m", "oa/m"} {
		for _, up := range []answer{
			moved(301, "/moved?x=1"), moved(302, "moved"), moved(303, "/moved"), moved(307, "/moved"), moved(308, upstreamURL+"/moved"), moved(308, otherURL+"/moved"), moved(300, "/moved"), moved(308, ""), moved(307, "http://[bad/"),
		} {
			post(fmt.Sprintf("%s moved %d to %q", model, up.Status, up.Headers["Location"]), decisionBody(model, `"x"`, small), up)
			cases[len(cases)-1].Then = &answer{Status: 200, Body: text(one(""))}
		}
	}
	post("moved in a circle", decisionBody("ts/m", `"x"`, small), moved(308, "/again"))
	names := func(n int) string {
		var b strings.Builder
		for i := range n {
			fmt.Fprintf(&b, `,"q%d":{"type":"noul"}`, i)
		}
		return "{" + strings.TrimPrefix(b.String(), ",") + "}"
	}
	for _, c := range [][2]string{
		{"subq/m", "{}"}, {"subq/m", names(129)}, {"oa/m", "{}"}, {"oa/m", names(401)}, {"auto", "{}"}, {"ts/m", "{}"},
		{"subq/m", `{"` + strings.Repeat("é", 101) + `":{"type":"noul"}}`}, {"subq/m", `{"a":{"type":"choice","criteria":{"x":null}}}`}, {"subq/m", `{"a":{"type":"score","criteria":[1]}}`}, {"oa/m", `{"a":{"type":"score","criteria":[1,2,3,4,5,6,7,8,9,10,11]}}`},
	} {
		post("limits of "+c[0], decisionBody(c[0], `"x"`, c[1]), answer{Status: 200, Body: text(`{"answers":{}}`)})
	}

	// Routes, compressed bodies and the management API.
	for _, r := range [][2]string{
		{"GET", "/v1/models"}, {"HEAD", "/v1/models"}, {"POST", "/v1/models"}, {"GET", "/v1/models/"}, {"GET", "/v1//models"}, {"GET", "/v1/./x/../models?a=b%20c"}, {"POST", "//v1/systemone"}, {"GET", "/v1/model%73"}, {"GET", "/v1%2Fmodels"}, {"GET", "/"},
		{"GET", "/a\"{b}?q=1"}, {"GET", "/%41%0a"}, {"GET", "/%zz"}, {"GET", "/%4"}, {"GET", "//v1/model%73"}, {"POST", "/a//b?x=%zz&y"}, {"HEAD", "/a//b"}, {"GET", "/a'&;=:@!*()//b"}, {"OPTIONS", "*"}, {"GET", "*"}, {"OPTIONS", "/v1/config"}, {"DELETE", "/v1/config"}, {"GET", "http://127.0.0.1/v1/config"}, {"GET", "http://other.example/v1/config"}, {"HEAD", "/v1/config"}, {"BREW", "/pot"}, {"GET", "/a/../../b/"}, {"GET", "/v1/config/test"},
	} {
		add(r[0]+" "+r[1], r[0], r[1], nil, "", ok)
	}
	for _, host := range []string{"-", "", "localhost", "LOCALHOST:1", "127.9.9.9", "[::1]", "[::1]:80", "::1", "[::ffff:127.0.0.1]:1", "::ffff:127.0.0.1", "0.0.0.0", "localhost.", "127.0.0.1.example", "127.1", "0177.0.0.1", "127.0.0.1:x", "[127.0.0.1]", "evil.example:7979", "localhost:80:80"} {
		add("config for Host "+host, "GET", "/v1/config", [][2]string{{"Host", host}}, "", ok)
	}
	for _, host := range []string{"a b", "a/b", "a\"b", "a<b", "a\\b", "a@b", "é", "!$%&()*+,-.:;='[]_~", "a?b", "a#b", "a^b", "a`b", "a{b", "a|b"} {
		add("models for Host "+host, "GET", "/v1/models", [][2]string{{"Host", host}}, "", ok)
	}
	jsonType := [][2]string{{"Content-Type", "application/json"}}
	for _, contentType := range []string{"application/json", "Application/JSON; charset=utf-8", "application/json;", "application/json; x", "application/json, text/plain", "application/jsonx", "text/plain", "", " application/json ", "application/json; charset=\"utf-8"} {
		add("reload with Content-Type "+contentType, "POST", "/v1/config/reload", [][2]string{{"Content-Type", contentType}}, "", ok)
	}
	for i, body := range []string{
		"", "null", "[]", "3", "{}", " {} ", "{} {}", "{}x", "{", `{"routing"`, `{"listen": "x"}`, `{"Routing": []}`, `{"routing": "x"}`, `{"routing": [1]}`, `{"routing": [null]}`, `{"attempt_timeout": "4s"}`, `{"attempt_timeout": "1500ms"}`, `{"attempt_timeout": "soon"}`, `{"attempt_timeout": 4}`, `{"attempt_timeout": "-4s"}`, `{"attempt_timeout": null}`,
		`{"providers": {"x": {"api_key": "k"}}}`, `{"providers": {"openai": {"api_key": "k", "nope": 1}}}`, `{"providers": {"openai": {"api_key": 3}}}`, `{"providers": {"openai": {"api_key": false}}}`, `{"providers": {"openai": {"api_key": []}}}`, `{"providers": {"openai": {"api_key": {}}}}`, `{"providers": {"openai": {"api_key": null}}}`, `{"providers": {"openai": {"api_key": true}}}`,
		`{"providers": {"openai": {"api_key": "k", "headers": {"X-Team": "v", "x-none": null, "x-blank": ""}}}}`, `{"providers": {"openai": {"api_key": "k", "headers": {"x-new": true}}}}`, `{"providers": {"ts": {"protocol": "systemone", "base_url": "http://upstream/", "api_key": true, "headers": {"x-team": true}}}, "routing": ["ts/m"]}`,
		`{"providers": {"ts": {"protocol": "systemone", "base_url": "http://upstream", "api_key": true}}}`, `{"providers": {"ts": {"protocol": "openai", "base_url": "http://upstream/", "api_key": true}}}`, `{"providers": {"openai": {"api_key_env": "SET"}}}`, `{"providers": {"openai": {"headers_env": {"x-a": "SET"}}}}`, `{"providers": {"openai": 3}}`, `{"providers": []}`, `{"providers": {"openai": null}}`, `{"providers": null, "routing": null}`, `{"routing": 3, "zz": 1}`, `{"zz": 1, "routing": 3}`, `{"routing": 3, "providers": {"openai": {"api_key": false}}}`, `{"attempt_timeout": "soon", "routing": 3}`, `{"routing": 3, "attempt_timeout": "soon"}`, `{"routing": [1, "a"], "attempt_timeout": 3}`,
		`{"providers": {"openai": {"api_key": "k"}, "openai": {"base_url": "http://x"}}}`, `{"providers": {"openai": {"api_key": "k"}}, "providers": {"subq": {"api_key": "k"}}}`, `{"routing": ["a/b"], "routing": []}`, `{"providers": {"openai": {"headers": {"a": "1"}, "headers": {"b": "2"}}}}`,
		`{"routing": ["x/y"], "routing": [null]}`, `{"providers": {"openai": {"headers": 3}}}`, `{"providers": {"openai": {"headers_env": {"a": 3}}}}`, `{"providers": {"openai": {"protocol": 3}}}`, `{"providers": {"a/~.b": {"protocol": 3}}}`, `{"providers": {"7": 3}}`, `{"attempt_timeout": "1h", "attempt_timeout": null}`, `{"attempt_timeout": "
"}`, `{"providers": {}}`, `{"providers": {"openai": {"api_key": "k", "headers": {}}}}`,
		`{"routing": ["ts/<m>"], "providers": {"ts": {"protocol": "systemone", "base_url": "http://a/<&>\u2028", "headers": {"x": "k"}}}}`,
	} {
		add(fmt.Sprintf("put %d", i), "PUT", "/v1/config", jsonType, body, ok)
	}
	for i, body := range []string{`{"model": "none/m"}`, `{"model": ""}`, "{}", `{"model": 3}`, `{"model": "x", "more": 1}`, `{"model": "ts/jev-latest"}`, `{"model": "oa/gpt-6-luna"}`, "", "[]", `{"model": "bare"}`} {
		add(fmt.Sprintf("test %d", i), "POST", "/v1/config/test", jsonType, body, ok)
	}
	body := decisionBody("ts/jev-latest", recordedState, questionsBody)
	compressed := func(enc string, data []byte) {
		add(fmt.Sprintf("encoding %q, %d bytes", enc, len(data)), "POST", "/v1/systemone", [][2]string{{"Content-Encoding", enc}}, string(data), ok)
	}
	gz, zs := gzipped(body), zstandard(body)
	twoGz, twoZs := append(gzipped(body[:40]), gzipped(body[40:])...), append(zstandard(body[:40]), zstandard(body[40:])...)
	for _, enc := range []string{"gzip", " X-GZIP "} {
		compressed(enc, gz)
	}
	for _, data := range [][]byte{nil, twoGz, gz[:5], gz[:20], gz[:len(gz)-3], append(bytes.Clone(gz), "junk after the end"...), []byte("not gzip at all")} {
		compressed("gzip", data)
	}
	for _, data := range [][]byte{nil, zs, twoZs, zs[:len(zs)-5], []byte("not zstandard at all")} {
		compressed("zstd", data)
	}
	compressed("GZIP", []byte("not gzip at all"))
	compressed("GZIP", gz[:len(gz)-3])
	compressed("zstd", wideZstandard(body))
	compressed("identity", []byte(body))
	compressed("br", []byte(body))
	compressed("gzip, zstd", gz)

	// Bodies with one byte changed, dropped or cut, from a fixed seed.
	random := rand.New(rand.NewPCG(1, 2))
	for i := range 60 {
		post(fmt.Sprintf("changed request %d", i), changed(random, decisionBody("ts/m", `{"a": [1.5, true, null, "\u00e9"]}`, questionsBody)), ok)
		post(fmt.Sprintf("changed systemone answer %d", i), decisionBody("ts/m", `"x"`, questionsBody), answer{Status: 200, Body: text(changed(random, recordedTypeSafe))})
		post(fmt.Sprintf("changed openai answer %d", i), decisionBody("oa/m", `"x"`, questionsBody), answer{Status: 200, Body: text(changed(random, recordedOpenAI))})
	}
	return cases
}

const changes = "{}[]\",:\\ 0-.eE+tnu/x\n\xff"

func changed(random *rand.Rand, body string) string {
	at := random.IntN(len(body))
	i := random.IntN(len(changes))
	c := changes[i : i+1]
	switch random.IntN(4) {
	case 0:
		return body[:at]
	case 1:
		return body[:at] + body[at+1:]
	case 2:
		return body[:at] + c + body[at:]
	}
	return body[:at] + c + body[at+1:]
}

func gzipped(body string) []byte {
	var b bytes.Buffer
	zw := gzip.NewWriter(&b)
	zw.Write([]byte(body))
	zw.Close()
	return b.Bytes()
}

func zstandard(body string) []byte {
	var b bytes.Buffer
	zw, _ := zstd.NewWriter(&b)
	zw.Write([]byte(body))
	zw.Close()
	return b.Bytes()
}

// wideZstandard compresses as a stream whose frame says no size and asks for the
// largest window that Go's decoder takes.
func wideZstandard(body string) []byte {
	var b bytes.Buffer
	zw, _ := zstd.NewWriter(&b, zstd.WithWindowSize(zstd.MaxWindowSize))
	zw.Write([]byte(body))
	zw.Flush()
	zw.Close()
	return b.Bytes()
}

func documentCases() []document {
	key := "api_key = \"k\"\n"
	custom := "[providers.c]\nprotocol = \"systemone\"\nbase_url = \"http://c\"\n"
	var cases []document
	for _, t := range []string{
		"", "# only a comment\n", "routing = []\n", "routing = [\"typesafe/m\"]\n[providers.typesafe]\n" + key, "Routing = [\"typesafe/m\"]\nATTEMPT_TIMEOUT = \"90s\"\n[providers.typesafe]\nAPI_KEY = \"k\"\n",
		"listen = \"127.0.0.1:1\"\nattempt_timeout = \"1500ms\"\n[log]\nenabled = true\ndir = \"~/x \\\"y\\\\\"\n[providers.openai]\n" + key, "listen = \"x\"\n", "[log]\n", "[log]\ndir = \"\"\n", "log = { enabled = false }\n", "LISTEN = \"x\"\n", "[Log]\ndir = \"d\"\n",
		"[providers]\n", "[providers.typesafe]\n" + key, "[providers.typesafe]\nbase_url = \"http://x/\"\n" + key, custom + "headers = { \"x a\" = \"1\", x-b = \"2\", X = \"\", \"\" = \"e\" }\n", custom + "[providers.c.headers]\nx-b = \"tab\\t<é\\u0001\\u007f\"\n[providers.c.headers_env]\nx-c = \"SET\"\n",
		"[providers.\"a.b c\"]\nprotocol = \"openai\"\n" + key, "providers.openai.api_key = \"k\"\nproviders.subq = { api_key = \"s\" }\n", "[providers.openai]\napi_key_env = \"SET\"\n", "[providers.openai]\napi_key_env = \"EMPTY\"\n", "[providers.openai]\napi_key_env = \"UNSET\"\n", "[providers.openai]\napi_key_env = \"SET\"\n" + key,
		"[providers.openai]\nheaders_env = { x-a = \"UNSET\" }\n", "[providers.openai]\napi_key = true\n", "[providers.openai]\nheaders = { x-a = true }\n", "[providers.openai]\napi_key = false\n", "[providers.openai]\napi_key = 3\n", "[providers.openai]\napi_key = \"\"\n",
		"[providers.openai]\n", "[providers.acme]\n" + key, "[providers.acme]\nprotocol = \"grpc\"\n" + key, "[providers.openai]\nprotocol = \"systemone\"\n" + key, "[providers.openai]\nprotocol = \"openai\"\n" + key, "[providers.acme]\nprotocol = \"systemone\"\n" + key, "[providers.acme]\nprotocol = \"openai\"\n" + key,
		"[providers.openai]\nheaders = { authorization = \"a\" }\n" + key, "[providers.openai]\nheaders = { x-api-key = \"a\", X-API-KEY = \"b\" }\n", "[providers.openai]\nheaders = { apikey = \"a\" }\nheaders_env = { ApiKey = \"SET\" }\n", "[providers.openai]\nheaders = { content-type = \"t\" }\n" + key, "[providers.openai]\nheaders = { \"é x\" = \"t\" }\n",
		"routing = [\"x\"]\n", "routing = [\"x/\"]\n", "routing = [\"typesafe/m\", \"a\\\"b/m\"]\n[providers.typesafe]\n" + key, "routing = [\"/m\"]\n", "attempt_timeout = \"soon\"\n", "attempt_timeout = \"0s\"\n", "attempt_timeout = \"-1s\"\n", "attempt_timeout = 4\n", "attempt_timeout = \"\"\n",
		"retries = 3\n", "b = 1\na = 2\n[z.y]\nx = 1\n[providers.openai]\nnope = 1\n" + key + "more = { deep = 1 }\n", "[[servers]]\na = 1\n[[servers]]\nb = 2\n", "a.b.c = 1\n", "x = { y = { z = 1 } }\n\"q r\" = 1\n\"\" = 2\n", "[log]\nlevel = \"x\"\n", "[a]\n[a.b.c]\nd = [ { e = 1 } ]\n",
		"routing = [\n", "routing = \"x\"\n", "routing = [1]\n", "listen = 3\n", "listen =\n", "a = 1\na = 2\n", "log = 3\n", "providers = 3\n", "[providers]\nopenai = 3\n", "[providers.openai]\nheaders = 3\n", "[providers.openai]\nheaders = { x = 3 }\n", "[providers.openai]\nheaders_env = { x = 3 }\n", "routing = [\"a\\qb\"]\n", "listen = \"\xff\"\n", "[[providers]]\n",
	} {
		cases = append(cases, document{Text: text(t)})
	}
	return cases
}
