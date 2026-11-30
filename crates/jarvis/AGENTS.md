# jarvis

Jarvis, a spoken assistant on any OpenAI-compatible chat API through `rig-core`
(Chat Completions wire, `reqwest` + `rustls`).

Modules (`lib.rs` holds `Osc`, `OscValue` and the re-exports):

- `worker.rs`: `Jarvis`, its thread and jobs; `ask.rs`: one question's model
  rounds, `PREAMBLE`, `plain`, and the fake chat server tests use.
- `settings.rs`: `Settings`, saving it and the key; `models.rs`: `/models`,
  `balance`, `supported_reasoning`.
- `wake.rs`: `question`, `correct_command`.
- `activity.rs`: `Progress`, `Action`, `History` and the action lines;
  `memory.rs`; `speech.rs`: `final_answer` and its sentences.
- `tools/`: `offered` (the tools a question gets) and `run` in `mod.rs`, then
  one module per tool family: `time`, `fetch`, `osc`, `screenshot/` (with
  its desktop and SteamVR sources), `vrchat`, `vrcx`, and `skills`.

Behaviour:

- `question(text)` returns the question, without the wake word, when a
  finished sentence starts with "Jarvis" or "Hey Jarvis" (ASCII
  case-insensitive, punctuation around the words ignored, not "Jarvisfoo" or
  "Hey there Jarvis"). `Jarvis` is `Clone`: clones share one worker.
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
  Asking with a different base URL or model than the previous question
  (`switched_model`; nitro doesn't count) forgets first (with memory on the
  saved session too, off only this run's: `Memory::clear`), and drops the
  cached output limit: the old history would only be a stale
  prompt-cache prefix. Only within a run: the first question after start never
  counts, so saved memory survives restarts.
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
- `models()` reads `/models` itself with reqwest, not through rig, whose listing
  drops OpenRouter's `supported_parameters` (`ModelInfo::parameters`) and
  `reasoning` block (`Reasoning`: mandatory, default on, supported and default
  effort). Limits are read as rig read them. `Settings::reasoning` is empty
  (model default, nothing sent), `off`, or an effort: OpenRouter gets
  `reasoning: {"effort"}` or `{"enabled": false}`, other APIs
  `reasoning_effort` (`none` for off). Compaction ignores it.
- `web_search` offers OpenRouter's `openrouter:web_search` server tool
  (`max_results` 3, `max_uses` 1 per request) through rig's
  `additional_params`, whose `tools` rig appends to the function tools; only
  when `is_openrouter(base_url)`, as other APIs may reject it. Not the legacy
  `plugins: [{"id": "web"}]`: OpenRouter documents that it always searches
  once per request, so every question and tool round searched. With the tool,
  the model decides, and `PREAMBLE` limits searching to current information.
  `offers_web_search_and_cache_marker_only_to_openrouter` checks the request
  body against a local fake server (no key or network).
- With the OSC tools, the model gets `get_height` (the eye height and the
  world's limits) and `set_height` (metres): it reads `/avatar` over OSCQuery
  once and sends `/avatar/eyeheight` clamped to
  `eyeheightmin`/`eyeheightmax` (0.2-5 m by default, `clamped_height`),
  refusing when `eyeheightscalingallowed` is false or the height is already
  at the limit. Live VRChat reported the height as
  `/avatar/eyeheight f = [0.735]`.
- Skills (`tools/skills.rs`): instructions in `assets/skills/*.md`, listed
  one line each in the `use_skill` tool's description and returned whole when
  the model calls it, so they cost the prompt little until used. A skill is
  offered only when every tool it names is. `resize_avatar` is
  "Jarvis, inflate" / "Jarvis, deflate": `get_height`, then `set_height`
  ±1 m; "inflate to <height>" / "deflate to <height>" is `set_height` alone.
  It is a model call like any question (it used to be handled on the worker
  without the model or key).
  With the VRChat tools: `host_hangout` (`create_instance`, then `invite`s),
  `join_friend` (`join`, else `request_invite`), `whats_happening` (VRCX,
  else `getFriends`), `check_notifications` (`notifications`, `respond` only
  when asked), `pick_world` and `browse_instances` (`world_instances`, then
  `join` when asked to move). With the OSC tools, `game_actions` (jump,
  mute through `MuteSelf` then `Voice`, walk, snap-turn, quick menu).
  A test checks every tool a skill names exists.
  Whole-command recognition aliases also accept "inflates", "inflated",
  "in flight" / "in-flight", "deflates", "deflated", "deflayed", "defleit" and
  "de flat" (case-insensitive, whitespace normalized). `correct_command(text)`
  uses that matcher (`size_command`) to replace the command with "inflate" or
  "deflate"
  in the app's final transcript before preview, chatbox, TTS and Jarvis dispatch,
  preserving the wake word and punctuation. Only when Jarvis is enabled;
  never rewrite ordinary STT text or fuzzy-match longer requests into avatar actions.
- `screenshot` (Linux and Windows) offers the `screenshot` tool (was
  `view_vr`; the `Settings` field was `vr_view`). While
  `jarvis_vr_capture::vr_active()` (the layer touched `vr.alive` in the last
  5 s) it asks the layer for the left eye
  (`request`, 3 s, `into_rgba`); otherwise `tools/screenshot/desktop.rs`
  reads VRChat's window
  over X11 (x11rb, no libxcb): the largest viewable `_NET_CLIENT_LIST` window
  whose `WM_CLASS` is `steam_app_438100`, `GetImage` in Z format, accepted only
  as 32-bit little-endian BGRX. Proton runs VRChat under XWayland on Wayland.
  Not checked live: XWayland may hand a fullscreen Vulkan window's frames
  straight to the compositor, leaving the X pixmap black or stale. On Windows
  `desktop_windows.rs` (beside it, same `desktop` module name, windows-sys)
  finds the
  window titled `VRChat` and draws its client area with `PrintWindow`
  (`PW_CLIENTONLY | PW_RENDERFULLCONTENT`, so DirectX content isn't black;
  exclusive fullscreen may still be). In VR on Windows the layer only sees
  VRChat in OpenXR mode; through SteamVR's OpenVR it is VRChat's desktop
  mirror. Not checked live; `cargo xwin clippy --target
  x86_64-pc-windows-msvc` builds it. Either image
  then gets a `thumbnail` to at most `VIEW_SIZE` (1024) px and a JPEG at
  quality 80, sent as an image part of the tool result (rig sends tool results
  with images as content arrays; OpenRouter passes them to Claude). Failures
  are text. Only questions and answers reach memory, never the image.
- `current_time` is always offered: local time with its UTC offset, UTC, and
  the time at an optional `utc_offset` (`parse_offset` takes `+5`, `-08:00`,
  `UTC+5:30`, `-0330`; no zone names, which would need a tz database). It is
  a tool, not a preamble line, because a preamble that changes every minute
  would defeat the prompt cache. Every request therefore needs a model with
  tool calls.
- `fetch_pages` offers the `fetch_page` tool. `ask()` loops over model calls
  with no round limit (the user's choice: a cap of 6, then 10, cut VRChat
  lookups off mid-search): tool calls are answered with `fetch::page_text`
  (errors go back as text) until the model replies without one. Only the final
  question/answer joins the history. Each tool call is cut off after 20 s and
  each model reply after 60 s, but a model that keeps calling tools keeps the
  question going. `osc_send` waits 800 ms and
  reports the value VRChat then holds, because an immediate re-check can still
  show the old value and led the model to loop. `tools/fetch.rs` is a trust boundary:
  http(s) only, every address the host resolves to must be public (no loopback,
  private, link-local or CGNAT, IPv4 inside IPv6 included), redirects are
  followed manually and rechecked, 10 s timeout, 2 MiB read, text trimmed to
  6000 characters. DNS rebinding between check and request is a noted shortcut.
- `osc_tools` offers `osc_query` (an OSCQuery node as `path type = value`
  lines, via `Osc::query`) and `osc_send` (`Osc::send`, which types avatar
  parameters from their OSCQuery declaration). `Jarvis::new` takes the host's
  `Arc<dyn Osc>` (poibox wraps its `Chatbox`), so there is one VRChat OSC
  connection and this crate needs no OSC dependency.
- `press` (OSC tools) sends `/input/<button>` 1, waits `seconds` (0.1 by
  default, 0.05-5, well inside the 20 s tool timeout), then 0. Only
  `BUTTONS`: jump, voice, run, move, look, comfort turns and the left quick
  menu; not the panic button (Safe Mode) or hand actions. Not checked against
  a live VRChat; the panel shows these with a gamepad icon.
- `vrcfury_internal` hides VRCFury bookkeeping (`VF<n>_TC_…` tracking control,
  `VF_…`/`VF<n>_` version markers) from `osc_query` listings and refuses it in
  `osc_send`; changing tracking control can disable head, hand or foot tracking.
  Avatar features such as `VF107_Accessories/Pentagram/Enabled` stay usable.
- `gogoloco_flight` (OSC tools) sets `Go/Float` to 1 (fly) or 0 (land) after
  checking the avatar has it, and reports what VRChat then holds. GoGoLoco
  only flies while VRChat's face or personal mirror is open, which OSC can't
  open or see: earlier `Go/Mirror` true plus `Go/Float` 1 was accepted but
  didn't fly (tested live, no mirror). So the tool refuses unless
  `mirror_open` is true, and tells the model to `ask_user` first. Not yet
  checked live with a mirror open. VRChat accepting a value is not proof of
  an effect, so `osc_send` tells the model to report what it set.
- `ask_user` is always offered: the model asks one spoken question and the
  turn ends with it as the answer (`Turn::asks`). For `REPLY_WINDOW` (60 s)
  `Jarvis::question(text)` (the panel's `Asker::question`) takes the next
  finished sentence whole, without the wake word, as the reply, once; any new
  question ends the wait. The question and reply reach memory like any
  exchange, so the model sees what it asked. `PREAMBLE` allows it only when
  the model can't go on without the user.
- `plain()` runs on every final reply: markdown links keep their label,
  citations (`[1]`), bare URLs, markdown symbols, list markers and emoji go,
  and lines join into one paragraph. Prompting alone does not stop search
  plugins adding them.
- Defaults: OpenRouter (`DEFAULT_BASE_URL`) and `anthropic/claude-haiku-5.5`;
  `nitro` appends OpenRouter's `:nitro` throughput routing to the model id.
- Each model round is streamed (`Model::stream`, read with `futures-util`'s
  `StreamExt`; 60 s for the whole reply), then `finish` gives the same
  `CompletionResponse` a call would, so tool calls and `web_searches` read it
  as before; rig rebuilds the chunks into the `chat.completion` document. The
  fake test server answers `"stream": true` requests with SSE chunks
  (`sse_chunks`, text in two pieces).
- The model is offered `final_answer` with a `sentences` array. Complete JSON
  string elements emit `Progress::Sentence` before later arguments arrive;
  incomplete strings and ordinary tool prefaces never commit speech. This call
  ends the question and takes precedence over any other calls in that response,
  so no actions run after a final-answer commitment. Plain-text replies remain
  supported through the normal final callback. Streaming and final arguments
  must have the same committed prefix; callbacks never repeat sentences.
  A gated fake SSE server waits for the first sentence callback before sending
  the next one, proving hosts can synthesize before model completion.
- `ask_with_activity` (`ask` passes a no-op) sends `Progress` on the worker
  thread: `Progress::Text` with the answer so far after each streamed piece
  (through `plain`), and an empty one when a round's text turns into tool
  calls, so hosts clear it; and `Progress::Action` with an `Action` for each
  action. Its `summary` is one line: tool calls as `name key=value…: ok` or
  the failure text (`describe_call`), screenshots with their caption, and
  OpenRouter web searches from
  the raw response (`web_searches`: `usage.server_tool_use.web_search_requests`
  and the hosts of `annotations[].url_citation`; the query isn't reported).
  Its `detail` is the call's pretty arguments and whole result (`call_detail`)
  or the searches' titles and URLs; `image` is the JPEG a screenshot sent.
- `Jarvis::history(saved, reply)` sends a `History` for hosts to show after a
  restart (`Memory::history`): leading summaries only as `summarized`, then the
  `Exchange`s (question, answer, actions). With `saved` it loads memory as a
  question would. Actions never reach the model: the worker collects each
  answer's `Action`s and `Memory` keeps them in `actions.json` beside
  the saved conversation, matched by question and answer text and pruned on
  save to exchanges still in it (so compaction drops them too). Images are
  base64 strings there (`base64_image`); entries saved as plain summary lines
  before details were kept still load (`SavedAction`). An unreadable file only
  loses the actions.
- `tools/screenshot/steamvr.rs`: between the OpenXR layer and the desktop
  window, the
  screenshot asks SteamVR's compositor for a stereo screenshot
  (`IVRScreenshots::TakeStereoScreenshot` into a temp folder, then its
  preview PNG, read once it decodes, 3 s at most), but only while SteamVR's
  scene process is VRChat (`steam.app.438100`), so desktop mode doesn't show
  SteamVR Home. OpenVR has one connection per process and `VR_ShutdownInternal`
  ends it for everyone, so jarvis never connects or disconnects: it uses the
  host's connection through `VR_GetGenericInterface` (poibox connects in the
  background while SteamVR runs; the tester does too). Without one it falls
  through. `openvr_sys` is pinned to poibox's 2.1.4 so both share one OpenVR.
  Not tested against a live SteamVR.
- `tools/vrchat.rs` (`Settings::vrchat_api`): VRChat's web API tools,
  offered once a session exists. `vrchat_api_search` scores the operations of
  the bundled spec (`assets/vrchat-openapi-3.0.json`, v1.23.0, MIT, license
  beside it; the version the `vrchatapi` crate is generated from) by query
  words; `vrchat_api_describe` lists an operation's parameters (path-level
  ones too), body and reply fields with `$ref`s named and one level deep;
  `vrchat_api_call` fills path parameters (percent-encoded), sends to the base
  URL only, and gives the status and slimmed JSON
  (`reply_text`: URL and empty fields dropped, `fields` keeps only the keys
  asked for, lists cut at whole items past 8000 characters with "showing K of
  N"). VRChat's guideline is "Do not make queries to the API more than once
  per 60 seconds", aimed at apps that poll all the time. Jarvis calls only
  when asked, so `Gate` (shared by default, fresh per test) allows a burst of
  `BURST` (5) calls a minute and refuses one past it with the seconds left,
  rounded up (waiting would outlast the 20 s tool timeout); a GET repeated
  inside the minute gets the reply already fetched. Login, verify and status
  don't go through it. 401 and 429 get their own messages. `friend_request`
  takes a `usr_…` id or an exact display name (case-insensitive), looked up
  with `searchUsers` first (two calls of the burst). Deprecated operations
  are left out. Refused: every `authentication` operation but `AUTH_READS`,
  always; `UNSAFE` (unfriend, block, delete, spend, group bans…) unless
  `vrchat_allow_unsafe` (off, so `Settings::default()` is safe too). A test
  checks every listed id is in the spec. Login (`login`, `verify`, `status`,
  `logout`, blocking) uses a `vrchatapi` `Configuration` whose client keeps
  cookies in a `reqwest` `Jar`; the cookies (`auth`, `twoFactorAuth`) go to
  `<config dir>/poibox/vrchat.session` (0600) and the password is never
  stored. A session without an `auth` cookie isn't saved, and one VRChat
  ended (401) is deleted, so the tools are only offered with a live one.
  Logging in drops the old `auth` cookie (VRChat would honour it over the
  credentials) but keeps `twoFactorAuth`. Basic auth sends both
  percent-encoded, as VRChat wants. `/auth/user`
  is read loosely (`displayName`, `requiresTwoFactorAuth`) rather than as the
  crate's full `CurrentUser`, so model drift can't break logging in; the 2FA
  verify calls are the crate's. The User-Agent is `poibox-jarvis/<version>
  <vrchat_contact>`; with no contact everything refuses. Tests use a fake
  server (`fake_vrchat`) and a temp session file.
- `tools/vrchat/social.rs`: tools that act for the user, offered with the
  VRChat API tools: `invite`, `request_invite`, `join`, `create_instance`
  (friends+ unless asked, `us` region), `notifications`, `respond`,
  `change_avatar`, `boop`, `world_instances`, and `friend_request`.
  `world_instances` reads one `getWorld` (the current world when none is
  named): its public `instances` (id, players) busiest first, 10 at most,
  with regions, the user's own marked, and `privateOccupants`; `join` also
  takes a listed `wrld_…:…` location. Each looks names up itself
  (`resolve_friend`, `resolve_user`, `resolve_world`, `current_location`)
  so the model never handles ids. With `Settings::vrcx` on, VRCX's friend
  list, visits and avatar cache answer first and cost no requests; otherwise
  online friends (`getFriends`), favourites then `searchWorlds`, and
  `getCurrentUser`'s `presence`. Invites, joins and boops only go to online
  friends, ids included, as misheard names would otherwise reach strangers.
  The tools read VRChat's whole reply (`Account::fetch`, through `json`);
  only `vrchat_api_call` gets the slimmed, cut text (`worded`), so a long
  reply such as `selectAvatar`'s account can't break a tool. All requests go
  through `Account::call`, so the burst limit caps how many actions a minute
  can take (`create_instance` can use all five).
- `tools/vrcx.rs` (`Settings::vrcx`, off): `vrcx_query` runs one SQLite SELECT on
  VRCX's database (`<config dir>/VRCX/VRCX.sqlite3`, Linux and Windows),
  offered when it exists, so friend and history questions cost VRChat no
  requests. It opens read-only with a 2 s busy wait (VRCX writes while it
  runs; the file is in rollback-journal mode) and creates `VIEWS` as temp
  views over the account whose `usr…_` tables were updated last (VRCX keeps a
  set per account; `memos` reads `main.memos`, as the view shares its name).
  Views a VRCX version can't build are left out. Then an authorizer allows
  only SELECT, reads and functions (not `load_extension`), never the
  `cookies` (VRCX's VRChat login) or `configs` tables; values over 1 MB are
  refused (`SQLITE_LIMIT_LENGTH`, so `zeroblob`/`printf` can't eat memory); a
  progress handler
  stops queries after 5 s; results are `|` lines, 50 rows and 8000
  characters at most, with "showing K of N". The tool's description lists
  the views and columns. Tests use a fixture database shaped like VRCX's.
- Costs: OpenRouter requests carry `usage: {"include": true}`, and each
  reply's `usage.cost` (rig keeps it in the rebuilt `raw`) goes to the host
  as `Progress::Cost`; summarizing memory isn't reported. `balance()` reads
  OpenRouter's `/credits` (`total_credits - total_usage`), `None` for other
  APIs.
- `Jarvis::clear` forgets this run's conversation but keeps the saved one
  (`Memory::clear`). Before each question `supported_reasoning` drops an effort
  the model's listing doesn't accept (not in `efforts`, or `off` when
  mandatory, or no reasoning parameter at all) so a choice left from another
  model can't fail every request; unlisted models and lists without parameters
  keep it.
- `Settings::load`/`save` keep the settings (serde, TOML) in
  `<config dir>/poibox/jarvis.toml`, renamed into place. `key` is
  `#[serde(skip)]`; `load` fills it from `load_key`, and moves a file that
  doesn't parse to `jarvis.toml.bad` so saving defaults can't lose it.
  Missing entries take `Settings::saved_defaults()` (OpenRouter, the default
  model, nitro, search, pages and OSC on; memory and screenshots off), which
  differ from
  `Settings::default()` (all empty or off, what tests build on). `Settings` has
  no `Debug`, so the key can't be printed: tests compare with `assert!(a == b)`.
  poibox still keeps its own `jarvis_*` entries in its `config.toml`.
- The API key is never in `config.toml`: `save_key`/`load_key` use
  `<config dir>/poibox/jarvis.key`, created with mode 0600; an empty key deletes
  it. `Settings::save` writes it after `jarvis.toml`; `save_key` is private,
  so no host saves it separately. Never log the key.
