# jarvis

Jarvis, a spoken assistant on any OpenAI-compatible chat API through `rig-core`
(Chat Completions wire, `reqwest` + `rustls`).

- `question(text)` returns the question when a finished sentence starts with
  "Jarvis" (case-insensitive, leading punctuation ignored, not "Jarvisfoo").
- `Jarvis::new()` runs one worker thread with a current-thread tokio runtime.
  `ask(settings, question, reply)` snapshots `Settings` (base URL, model,
  nitro, memory, key) per question; `reply` runs on the worker with the answer
  or error. Requests time out after 60 s. `forget()` clears the memory.
- `memory.rs` (rig-memory, `fs` feature): the history is a rig `Conversation`
  of final questions and answers only, sent whole. It is append-only so the
  provider's prompt cache keeps matching its prefix; a sliding window would
  change the prefix every question. Past `COMPACT_AT` (~4000 estimated tokens)
  everything but the newest `KEEP_MESSAGES` becomes one summary
  (`prepare_compaction_at` cut on a question, `summary_request` with a short
  voice-assistant focus, `apply_summary`), run after the reply is sent. With
  `memory` on, the conversation loads lazily from a `DirStore` in
  `<data dir>/poibox/jarvis-memory` (created 0700) and is saved after each
  answer and compaction; off, it lasts until the app closes and nothing is
  written. Forget removes the folder.
- Caching: through OpenRouter, requests carry top-level `cache_control:
  {"type": "ephemeral"}` (`marks_cache`) except for upstreams that cache on
  their own (`openai/`, `deepseek/`, `x-ai/`, `groq/`), as rig's OpenRouter
  dialect does. The generic OpenAI client used here maps rig's
  `CacheRetention` with OpenAI's rules, so the marker goes in
  `additional_params`. Anthropic only caches prefixes above its minimum
  length, so short conversations may not hit the cache.
- `PREAMBLE` asks for extremely brief, plain spoken answers: replies are spoken
  and shown in a 144-character chatbox. History keeps only questions and
  answers, not the searches behind them, so it tells the model to trust
  earlier answers (live, it otherwise appended "my earlier answer wasn't
  verified"). It also forbids naming sources unless asked; asked, it can only
  say it searched, since the results aren't kept.
- Model parameters come from the base URL's `/models` listing (`models()`, also
  used for the app's searchable dropdown): `max_output_tokens` caps
  `max_tokens` at 8192 at most, leaving room for reasoning. No sampling
  parameters are sent; some models (Claude Haiku 5.5) reject non-default values.
- `web_search` offers OpenRouter's `openrouter:web_search` server tool
  (`max_results` 3, `max_uses` 1 per request) through rig's
  `additional_params`, whose `tools` rig appends to the function tools; only
  when `is_openrouter(base_url)`, as other APIs may reject it. Not the legacy
  `plugins: [{"id": "web"}]`: OpenRouter documents that it always searches
  once per request, so every question and tool round searched. With the tool,
  the model decides, and `PREAMBLE` limits searching to current information.
  `offers_web_search_and_cache_marker_only_to_openrouter` checks the request
  body against a local fake server (no key or network).
- "Jarvis, inflate" / "Jarvis, deflate" (the whole question, trailing
  punctuation ignored) are `size_command`s handled on the worker without the
  model, key or memory: `resize` reads `/avatar` over OSCQuery once and sends
  `/avatar/eyeheight` ±1 m, clamped to `eyeheightmin`/`eyeheightmax` (0.2-5 m
  by default). It refuses when `eyeheightscalingallowed` is false or the
  height is already at the limit. Live VRChat reported the height as
  `/avatar/eyeheight f = [0.735]`.
  Whole-command recognition aliases also accept "inflates", "inflated",
  "in flight" / "in-flight", "deflates", "deflated", "deflayed", "defleit" and
  "de flat" (case-insensitive, whitespace normalized). `correct_command(text)`
  uses the same matcher to replace the command with "inflate" or "deflate"
  in the app's final transcript before preview, chatbox, TTS and Jarvis dispatch,
  preserving the wake word and punctuation. Only when Jarvis is enabled;
  never rewrite ordinary STT text or fuzzy-match longer requests into avatar actions.
- `vr_view` (Linux) offers `view_vr`: `jarvis_vr_capture::request` (3 s),
  `into_rgba`, a `thumbnail` to at most `VIEW_SIZE` (1024) px and a JPEG at
  quality 80, sent as an image part of the tool result (rig sends tool results
  with images as content arrays; OpenRouter passes them to Claude). Failures
  are text. Only questions and answers reach memory, never the image.
- `current_time` is always offered: local time with its UTC offset, UTC, and
  the time at an optional `utc_offset` (`parse_offset` takes `+5`, `-08:00`,
  `UTC+5:30`, `-0330`; no zone names, which would need a tz database). It is
  a tool, not a preamble line, because a preamble that changes every minute
  would defeat the prompt cache. Every request therefore needs a model with
  tool calls.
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
  lines, via `Osc::query`) and `osc_send` (`Osc::send`, which types avatar
  parameters from their OSCQuery declaration). `Jarvis::new` takes the host's
  `Arc<dyn Osc>` (poibox wraps its `Chatbox`), so there is one VRChat OSC
  connection and this crate needs no OSC dependency. The size commands use it
  too.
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
