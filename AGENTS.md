# jarvis: notes for agents

Rust 2024 workspace for Jarvis, the spoken assistant poibox embeds: answers on
any OpenAI-compatible chat API through rig, VRChat avatar and OSC tools, web
search, memory, and a screenshot tool. `README.md` is for users of the
library; keep developer notes here and in each crate's `AGENTS.md`.

## Crates

- [jarvis](crates/jarvis/AGENTS.md): the assistant, its tools and memory
- [jarvis_vr_capture](crates/jarvis_vr_capture/AGENTS.md): OpenXR layer that
  copies the left eye for the `screenshot` tool (Linux and Windows)
- `jarvis_panel`: Jarvis as an embeddable egui widget (`JarvisPanel::new(ctx,
  osc)`, then `panel.ui(ui)` each frame, filling the `ui` it's given): the chat
  with every action Jarvis reports (`ask_with_activity`) in grouped boxes, the
  message box with model and thinking pickers, and the settings page. It
  saves its settings with `Settings::save` (`~/.config/poibox/jarvis.toml`)
  and the API key with `save_key` as it changes; a failed key save shows on the
  settings page with a retry. Hosts don't save the key.
  Memory starts on, so the conversation and its actions resume
  (`Jarvis::history`); that is poibox's saved conversation, shared with it.
  `panel.asker(ctx)` gives the host an `Asker` for spoken questions: from any
  thread it asks the panel's Jarvis with the panel's current settings (shared
  each frame) and shows the question, actions and answer in the chat through
  the panel's channels, tagged with the chat at asking time. The answer also
  goes to the host's callback. It never waits for the panel to be drawn, as
  the host window may be minimized while its user is in VR.
  Hosts find questions with `Asker::question(text)` rather than
  `jarvis::question`, so a reply to `ask_user` needs no wake word.
  `Asker::ask_with_speech` also reports committed final-answer sentences for
  early synthesis. Plain-text providers still use the final callback; hosts
  must avoid speaking that complete reply again after sentence callbacks.
  The host installs egui_extras's image loaders (SVG icons, JPEG
  screenshots). `theme::apply` and the IBM Plex fonts (`assets/fonts`, SIL
  OFL) are copies of poibox's `theme.rs` (plus `weak_text_color`); keep them
  in step by hand.
- `jarvis_tester`: the panel in a window (`cargo run -p jarvis_tester`),
  connected to the running VRChat through poibox's `poibox_osc` (a git
  dependency, hence `net.git-fetch-with-cli` in `.cargo/config.toml`).

## Host apps

- poibox depends on this repository over git
  (`HoppouDev/jarvis`, private, pinned by its `Cargo.lock`). Its cargo config
  sets `net.git-fetch-with-cli`, so fetches use the system git and its SSH
  keys. Update there with `cargo update -p jarvis`.
- The host supplies the VRChat connection as `Arc<dyn Osc>` and builds
  `-p jarvis_vr_capture` to ship the layer library beside its executable.
- `openvr_sys` stays on 2.1.4, poibox's (through `openvr` 0.9): jarvis uses the
  host's SteamVR connection, which needs one OpenVR library per process.
- `openxr-sys` stays on 0.13, the version poibox's `openxr` 0.21 uses: only
  one crate may link `openxr_loader` per build.

## Build and conventions

- Run cargo at below-normal priority so VRChat doesn't lag:
  `nice -n 10 cargo build` on Linux,
  `cmd /c "start /belownormal /b /wait cargo build"` on Windows. Same for
  `prek`.
- Rust uses hard tabs (`rustfmt.toml`); dependencies belong only in
  `[workspace.dependencies]`.
- Conventional commits, checked by `cog verify`.
- prek hooks: whitespace, TOML, rumdl, rustfmt, Clippy `-D warnings` and
  `cargo test --workspace`.
- Tests never touch the network, a real API key or a live VRChat (fake chat
  server, local temp folders); the ignored ones need network. Never send OSC
  to a live VRChat from a test, and never print the key.
