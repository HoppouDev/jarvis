# poibox_jarvis

Jarvis, a spoken assistant on any OpenAI-compatible chat API through `rig-core`
(Chat Completions wire, `reqwest` + `rustls`).

- `question(text)` returns the question when a finished sentence starts with
  "Jarvis" (case-insensitive, leading punctuation ignored, not "Jarvisfoo").
- `Jarvis::new()` runs one worker thread with a current-thread tokio runtime and
  keeps the last `HISTORY_TURNS` exchanges. `ask(settings, question, reply)`
  snapshots `Settings` (base URL, model, nitro, key) per question; `reply` runs
  on the worker with the answer or error. Requests time out after 60 s.
- `PREAMBLE` asks for extremely brief, plain spoken answers: replies are spoken
  and shown in a 144-character chatbox.
- Model parameters come from the base URL's `/models` listing (`models()`, also
  used for the app's searchable dropdown): `max_output_tokens` caps
  `max_tokens` at 8192 at most, leaving room for reasoning. No sampling
  parameters are sent; some models (Claude Haiku 5.5) reject non-default values.
- `web_search` adds OpenRouter's `plugins: [{"id": "web", "max_results": 3}]`
  through rig's `additional_params`, only when `is_openrouter(base_url)`: other
  APIs may reject it. OpenRouter uses a model's native search where it exists,
  so Claude decides when to search. `sends_the_web_plugin_only_to_openrouter`
  checks the request body against a local fake server (no key or network).
- `fetch_pages` offers the `fetch_page` tool. `ask()` loops up to `MAX_ROUNDS`
  model calls: tool calls are answered with `fetch::page_text` (errors go back
  as text) until the model replies. Only the final question/answer joins the
  history. Each tool call is cut off after 20 s. The last round sends
  `tool_choice: none` (tool definitions kept: Anthropic rejects tool history
  without them), so the model always answers. `osc_send` waits 800 ms and
  reports the value VRChat then holds, because an immediate re-check can still
  show the old value and led the model to loop. `fetch.rs` is a trust boundary:
  http(s) only, every address the host resolves to must be public (no loopback,
  private, link-local or CGNAT, IPv4 inside IPv6 included), redirects are
  followed manually and rechecked, 10 s timeout, 2 MiB read, text trimmed to
  6000 characters. DNS rebinding between check and request is a noted shortcut.
- `osc_tools` offers `osc_query` (an OSCQuery node as `path type = value`
  lines, via `Chatbox::query`) and `osc_send` (`Chatbox::send`, which types
  avatar parameters from their OSCQuery declaration). `Jarvis::new` takes the
  app's `Chatbox`, so there is one VRChat OSC connection.
- `vrcfury_internal` hides VRCFury bookkeeping (`VF<n>_TC_…` tracking control,
  `VF_…`/`VF<n>_` version markers) from `osc_query` listings and refuses it in
  `osc_send`; changing tracking control can disable head, hand or foot tracking.
  Avatar features such as `VF107_Accessories/Pentagram/Enabled` stay usable.
- No GoGoLoco flight recipe: `Go/Mirror` true plus `Go/Float` 1 was accepted
  and held by VRChat but did not fly (tested live). VRChat accepting a value is
  not proof of an effect, so `osc_send` tells the model to report what it set.
- `plain()` runs on every final reply: markdown links keep their label,
  citations (`[1]`), bare URLs, markdown symbols, list markers and emoji go,
  and lines join into one paragraph. Prompting alone does not stop search
  plugins adding them.
- Defaults: OpenRouter (`DEFAULT_BASE_URL`) and `anthropic/claude-haiku-5.5`;
  `nitro` appends OpenRouter's `:nitro` throughput routing to the model id.
- The API key is never in `config.toml`: `save_key`/`load_key` use
  `<config dir>/poibox/jarvis.key`, created with mode 0600; an empty key deletes
  it. Never log the key.
