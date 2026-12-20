---
type: "Reference"
title: "REST request pipeline"
openwiki_generated: true
verified:
  - by: openwiki/0.10.1
    at: 2026-12-20T01:26:21.182Z
sources:
  - id: openwiki-source-e1ec3e7855b0ddf0f8c54e71
    resource: repo://crates/ferrocord/src/main.rs
generated: { by: "claude-code", at: "2026-12-20T01:26:21.182Z" }
---


# REST request pipeline

After [interception](connection-routing.md) of a REST host (`discord.com`, `canary.discord.com` or `ptb.discord.com`), the proxy serves HTTP/1.1 to the client and speaks HTTP/1.1 to Discord over one upstream connection. Every client request goes through `proxy_request` in `crates/ferrocord/src/main.rs`. The hooks it calls are defined in [Plugin API](../plugins/plugin-api.md); the gateway counterpart is the [gateway pipeline](gateway-pipeline.md).

## Order of steps

1. **Note the request.** The method and path are logged at debug level through `loggable_path` (see below), and the overlay link state is told about the request so it can work out which channel you are viewing (see [Proxy link](../overlay/proxy-link.md)).
2. **Decide.** `decide` calls `on_request(method, path)` on enabled plugins and the first answer that is not `Pass` wins.
   - `Drop`: the client gets a canned `204 No Content` and nothing reaches Discord.
   - `Replace(json)`: the client gets a canned `200` carrying that JSON.
   - `Pass` (or `ReplaceEvents`, which is gateway-only and never arises here) continues. The config read lock is taken per on/off check and never held across a plugin call.
3. **Ask who wants the response.** If any enabled plugin's `wants_response(method, path)` is true, the request's `Accept-Encoding` header is removed so Discord answers with plain, uncompressed JSON that can be edited.
4. **Edit the query.** Every enabled plugin's `on_request_query` edits the query string in order, and if it changed, the request URI is rewritten to `path?query`. The original query is kept for the response hook.
5. **Rewrite the body** (below).
6. **Send upstream.** The sender is locked to serialise requests, since one HTTP/1 connection serves one at a time, and `ready()` is awaited first because sending fails while the previous response is still finishing. The lock is released once the response head arrives; the body streams afterwards.
7. **Rewrite the response** if step 3 said a plugin wants it; otherwise stream it back untouched.

## Request body rewriting

`rewrite_body` only touches a body when **both** hold: the `Content-Type` starts with `application/json`, and a `Content-Length` header is present and at most 1 MiB. Everything else (uploads, multipart, large bodies) streams through untouched. A chunked JSON body without a `Content-Length` also passes unedited, a documented shortcut.

For an eligible body, the whole body is buffered and parsed. Unparseable bodies are forwarded byte for byte. Otherwise `on_request_body` runs on **every** enabled plugin in registration order, each editing the same value (unlike `decide`, there is no winner, because two plugins may both change one message send, for example TextReplace then ClearURLs). Only if the value actually changed is it re-serialised and `Content-Length` updated.

## Response rewriting

`rewrite_response` applies only to plain JSON: the response must have an `application/json` content type and **no** `Content-Encoding`, which the stripped `Accept-Encoding` normally ensures. Anything else streams through. For a JSON response, the whole body is buffered and parsed, and each enabled plugin that asked for it edits it through `on_response_body`, which also receives the client's original query. If the value changed, it is re-serialised. In every case `Transfer-Encoding` is removed and a fixed `Content-Length` is set, because the body is now whole. Buffering has no size cap, a shortcut that is fine for the message lists plugins ask for (at most 100 messages); NoBlockedMessages uses this path (see [Built-in plugins](../plugins/built-in-plugins.md)).

## Canned responses

A dropped or replaced request is answered by the proxy itself with `canned`, a response built from a status and an in-memory body. No upstream request is made, so Discord never sees dropped requests such as NoTrack's `/science` calls or SilentTyping's typing indicator.

## Log redaction

`loggable_path` cuts a path after the webhook id when it contains `/webhooks/`, because webhook URLs carry a secret token after the id (`/webhooks/{id}/{token}`). Debug logs about requests, drops, replaces and rewrites all print the redacted form. Tokens, `Authorization` headers and message content are not logged to the console as a rule (see [Plugin API](../plugins/plugin-api.md)).
