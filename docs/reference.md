# brout reference

## Config

The default config path is `$XDG_CONFIG_HOME/brout/config.toml`, or
`~/.config/brout/config.toml` when `XDG_CONFIG_HOME` is unset. `serve`, `logs`,
`logs show`, `replay`, `reload`, `test`, and `service install` accept
`--config`. `replay`, `reload`, and `test` call the running `serve` at the
config's `listen`, on 127.0.0.1 when `listen` names every address such as
`0.0.0.0:7979`, or at `--url`.
`service status` reads the config path from the installed plist.

| Field | Default | Meaning |
| --- | --- | --- |
| `listen` | `127.0.0.1:7979` | HTTP listen address |
| `routing` | Empty | Ordered provider-prefixed model IDs for auto requests |
| `attempt_timeout` | `4s` | Positive Go duration for each provider attempt |
| `providers.<name>.protocol` | The built-in provider's | `openai` (POST `/v1/decisions`) or `systemone` (POST `/v1/systemone`); required for a custom name |
| `providers.<name>.api_key` | Unset | Provider key in the config, sent as `Authorization: Bearer <key>` |
| `providers.<name>.api_key_env` | Unset | Environment variable holding the provider key, for foreground use |
| `providers.<name>.base_url` | Provider's URL | API root, without `/v1/systemone` or `/v1/decisions`; required for a custom `systemone` provider |
| `providers.<name>.headers` | Empty | Header name to value, sent on every request to the provider |
| `providers.<name>.headers_env` | Empty | Header name to environment variable holding its value, for foreground use |
| `log.enabled` | `true` | Request logging |
| `log.dir` | `$XDG_STATE_HOME/brout/logs`, or `~/.local/state/brout/logs` | JSONL directory; `~/` expands to HOME |

The built-in provider names are `typesafe` and `subq`, which speak
`systemone`, and `openai`, which speaks `openai`. They need no `protocol`; if
one is set, it must match. Any other section name is a custom provider and must
set `protocol`. A custom `openai` provider defaults to `https://api.openai.com`.
A custom `systemone` provider has no default `base_url` and no known limits. The
provider name prefixes the provider's model IDs, such as `gateway/gpt-6-luna`,
in routing, requests, responses, errors, and the request log.

Each configured provider needs at least one of `api_key`, `api_key_env`,
`headers`, or `headers_env`, and at most one of `api_key` and `api_key_env`.
Header names are case-insensitive. A header may be set once across
`headers`, `headers_env`, and the API key, which sets `Authorization`. brout
sets `Content-Type` itself, so neither header map may set it. A provider with
only headers sends no `Authorization` header. Every routing entry must name a
configured provider. Unknown config fields are errors. `serve` loads config
at startup, and loads the providers, routing, and `attempt_timeout` again on
`brout reload` or `POST /v1/config/reload`. `listen` and `[log]` change only
on a restart. A config file must hold each secret itself: `true` in place of
a secret is an error in the file. A Go program checks a document by the same rules through the
`gateway` package, whose `gateway.File` store reads and writes this file.

## Provider limits

These bounds combine the provider documentation with live measurements on
2026-10-25. Unknown bounds are left to the provider.

| Provider | Questions | Choice options | Score levels | Context | Request body |
| --- | --- | --- | --- | --- | --- |
| TypeSafe | Unknown | 1 to 255 | 1 to 10 | About 32.8K tokens, measured on jev-1.14.0 | 32 MiB |
| SubQ | 1 to 128 | 2 to 255 | 2 to 10 | 384K tokens, documented | 13 MiB |
| OpenAI | 1 to 400 | 2 to 255 | 2 to 10 | Unknown | Unknown |

SubQ question names have a documented limit of 100 characters. SubQ has not
been tested against the live API. The adapters enforce question counts, choice
counts, score counts, and the SubQ name limit. brout does not count tokens or
enforce provider-specific body sizes. It accepts at most 64 MiB after
decompression. A provider context or body-size rejection is returned without
failover.

Sources: [TypeSafe System One](https://docs.typesafe.ai/api/system-one),
[SubQ Decisions API](https://docs.subq.ai/endpoints/decisions-api/), and
[OpenAI Decisions](https://developers.openai.com/api/docs/guides/decisions).

TypeSafe and SubQ receive System One requests. OpenAI receives a translated
`POST /v1/decisions` request: text state becomes text input, object state becomes
`input_json`, and array state becomes `input_json` wrapped as `{"state": [...]}`.
brout maps `noul` to a predicate, choice criteria to choices, and score criteria
to levels labeled `"0"`, `"1"`, and so on. The answer is mapped back to System
One. An OpenAI refusal is a 422 `rejected` error naming the question.

## HTTP contract

`POST /v1/systemone` accepts a JSON body with these fields:

| Field | Meaning |
| --- | --- |
| `model` | Optional. Absent, null, empty, or `"auto"` uses the routing list. Otherwise a `<provider>/<model>` ID. |
| `state` | Required string, object, or array |
| `questions` | Required object of question names to question objects |

Question objects have `type`, optional `instructions`, and `criteria`.
`instructions` can be text or JSON. A `noul` takes optional criteria keyed by
`"true"` and `"false"`. TypeSafe requires a `noul` to have at least one of
`instructions` or `criteria`. Omitting both produces a 400 provider rejection
without failover. A `choice` takes an object of option names to descriptions
(including null). A `score` takes an ordered array of level descriptions.
Top-level `assets`, `images`, and `box` questions are unsupported.

Accepted encodings are plain JSON, gzip, x-gzip, and zstd. A successful response
has HTTP 200 and this form:

```json
{
  "model": "typesafe/jev-1.14.0",
  "answers": {"billing": {"type": "noul", "noul": 0.99}},
  "usage": {"input_tokens": 40, "output_tokens": 1}
}
```

This is an illustrative response. Every response carries a `Brout-Request-Id`
header. Choice answers have `choice`, `confidence`, and `probabilities`. Score
answers have `score`, `confidence`, `legend`, and `probabilities`. Scores can
fall between level indices. The response model includes the provider and the
upstream model version when the provider returns one.

`GET /v1/models` lists `auto` followed by the configured routing entries. It is
a routing list, not an upstream model catalog.

Errors have the form
`{"detail":{"error_type":"...","message":"..."}}`.

| `error_type` | HTTP status | Cause |
| --- | --- | --- |
| `invalid_request` | 422, 415 for unsupported encoding, 400 for a body read failure | Invalid JSON, fields, questions, or encoding |
| `unsupported` | 422 | Assets, images, or box questions |
| `unknown_model` | 422 | Bare model name, missing model component, or unconfigured provider |
| `limit` | 422 | A named model's known limits reject the request |
| `no_model_fits` | 422 | No routing model fits, or the routing list is empty |
| `rejected` | Provider's status; 422 for an OpenAI refusal | Provider rejection without failover |
| `unavailable` | Provider's status; 502 for a connection or invalid upstream response; 504 for a timeout | A named attempt failed |
| `unavailable` | 503 | Every auto attempt failed |
| `body_too_large` | 413 | Body exceeds 64 MiB after decompression |
| `canceled` | 499 in the log | Caller canceled the request |
| `not_found` | 404 | Unknown HTTP path or method |
| `invalid_config` | 422 | The management API refused a document; see [Management API](#management-api) |
| `forbidden` | 403 | A management request failed one of the [checks](#management-api) |
| `internal` | 500 | Unexpected internal error |

An unavailable attempt is a connection error, timeout, HTTP 401, 402, 403, 429,
or any 5xx. Other 4xx responses are rejections. brout logs every attempt and
prints a line to stderr for each failover. brout never retries an attempt.

## Management API

`brout serve` also serves these routes. They manage the document: the
providers, `routing`, and `attempt_timeout` of `config.toml`, without
`listen` and `[log]`.

| Request | Answer |
| --- | --- |
| `GET /v1/config` | 200, the document with `true` for each secret |
| `PUT /v1/config`, a document | 200, the document as stored. 422 `invalid_config` when it breaks a rule |
| `POST /v1/config/test`, `{"model": "gateway/gpt-6-luna"}` | 200, the attempt, whether or not the model answered |
| `POST /v1/config/reload` | 200, the document read again from `config.toml`. 422 `invalid_config` when the file breaks a rule |

The document as `GET /v1/config` returns it:

```json
{
  "routing": ["typesafe/jev-latest", "gateway/gpt-6-luna"],
  "attempt_timeout": "4s",
  "providers": {
    "typesafe": {"api_key": true},
    "gateway": {"protocol": "openai", "base_url": "https://gateway.example.com/openai", "headers": {"x-api-key": true}}
  }
}
```

The fields and rules are those of the [config](#config), with the same names.
Empty fields are left out. A secret is a provider's `api_key` or the value of
any entry in its `headers`. A read returns `true` in place of each secret
that is set, and never a secret's value. In a `PUT`, a secret is a string or
`true`. `true` keeps the secret stored for the provider of the same name, and
is refused when no secret is stored there, or when that provider's `base_url`
or `protocol` changed. A `PUT` replaces the whole document: a provider or
header left out is removed. A field that is not part of the document, such as
`listen`, is a 422 `invalid_request`.

A `PUT` that passes the rules is saved before it applies. `serve` rewrites
`config.toml` through a temporary file and a rename, with mode 600, keeps
`listen` and `[log]`, and drops the file's comments. The next request uses
the new document. Applying calls no provider. A refused `PUT` or reload
leaves the document and the file as they were.

A refused document answers 422 with the field it breaks, spelled as in
`config.toml`:

```json
{"detail":{"error_type":"invalid_config","field":"routing[1]","message":"routing entry \"gatewy/gpt-6-luna\" names provider \"gatewy\", which has no [providers.gatewy] section"}}
```

`field` is absent when the error names no field, such as a reload of a file
that is not valid TOML.

The test answer is one attempt:

```json
{"model": "gateway/gpt-6-luna", "status": 401, "error": "gateway/gpt-6-luna answered 401: invalid API key", "duration_ms": 112}
```

`status` is the provider's HTTP status, or 0 when it sent no response or the
model cannot be called, such as one whose provider is not configured.
`error` is absent when the model answered. A test sends one choice question
and takes one attempt timeout at most.

The management API has no token. A request answers 403 `forbidden`, naming
the check, unless the connection arrived on a loopback address, the `Host`
header names a loopback address or `localhost`, and a request other than
`GET` says `Content-Type: application/json`, with or without a body. The
first check keeps out other machines. The second keeps out a web page that
points its own name at 127.0.0.1, and the third a page that posts a form,
even an empty one to `/v1/config/reload`. The decision API makes
none of these checks. Management requests are not written to the request log.

## Request log entry

Only `POST /v1/systemone` is logged, including failed requests. Other HTTP paths
have request IDs but no log entries. The request log contains one JSON object
per line in `YYYY-MM-DD.jsonl`, with the day in UTC. This is an illustrative
version 1 entry, formatted for reading:

```json
{
  "v": 1,
  "id": "20261025-153012-7f3a9c",
  "time": "2026-10-25T15:30:12.123Z",
  "duration_ms": 412,
  "requested_model": "auto",
  "model": "typesafe/jev-1.14.0",
  "status": 200,
  "attempts": [
    {"model": "typesafe/jev-latest", "status": 200, "duration_ms": 405}
  ],
  "replay_of": null,
  "request": {
    "state": "I was charged twice.",
    "questions": {"billing": {"type": "noul", "instructions": "Is this about billing?"}}
  },
  "response": {
    "model": "typesafe/jev-1.14.0",
    "answers": {"billing": {"type": "noul", "noul": 0.99}},
    "usage": {"input_tokens": 40, "output_tokens": 1}
  }
}
```

`requested_model` is null when the body could not be parsed, and `model` is null
when no model answered. Each failed attempt adds an `error` string. Attempt
status 0 means that the provider sent no HTTP response. `replay_of` is the
original request ID for a replay, otherwise null.

`request` is the full decompressed body, a string when the body is not JSON,
or null when the body could not be read. `response` is the body sent to the
caller, including errors. An ID starts with its UTC day, so show and replay
look in one daily file. Logs have no retention limit. A failed append prints
to stderr and does not fail the request. Readers skip torn or unknown-version
lines with a stderr note.
