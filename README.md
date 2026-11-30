# Jarvis

A spoken assistant for VRChat apps, as a Rust library. Questions are sentences
that start with "Jarvis"; answers are one short, plain spoken sentence.

- Works with any OpenAI-compatible chat API through
  [rig](https://github.com/0xPlaygrounds/rig); OpenRouter and Claude Haiku 5.5
  by default, with prompt caching and model limits read from the API.
- Tools: web search (OpenRouter, only when a question needs current facts),
  reading public web pages, the date and time at any UTC offset, reading and
  setting avatar parameters over OSCQuery, and screenshots of what the user
  sees: their left eye in VR, or VRChat's window (Linux and Windows).
- VRChat's web API, once logged in: Jarvis looks operations up in the bundled
  spec and calls them as you, with unsafe ones (unfriending, blocking,
  deleting, spending) blocked unless allowed.
- Social actions by voice, to online friends only: invite, join, ask for an
  invite, create an instance ("make a friends plus in The Black Cat and
  invite Bob"), answer notifications, switch to a favourite avatar, boop,
  and browse a world's public instances ("are there busier instances
  here?") and move to one.
- VRCX's local database, if you use VRCX: friends, bios, where friends were
  and whom you met, answered without VRChat requests.
- In-game actions over OSC: jump, mute or unmute, walk, turn, GoGoLoco
  flight (once you say a face or personal mirror is open), open the quick
  menu.
- Jarvis can ask you a question back when it needs your answer; your next
  sentence is the reply, without "Jarvis".
- "Jarvis, inflate" and "Jarvis, deflate" change avatar height by 1 m, through
  the `resize_avatar` skill and the height tools.
- Memory with rig-memory: conversations are kept between runs and summarized
  as they grow.

[poibox](https://github.com/HoppouDev/poibox) embeds it. A host creates
`jarvis::Jarvis::new(osc)` with its VRChat OSC connection (an `Osc`
implementation, or `None`) and calls `ask(settings, question, reply)`.

## Screenshots

In desktop mode Jarvis reads VRChat's window: over X11 on Linux (XWayland on
Wayland), with `PrintWindow` on Windows. In VR, `jarvis_vr_capture` copies the
left eye; it is an implicit OpenXR API layer, so it sees VRChat when it runs
through OpenXR: on Linux through SteamVR and xrizer or its native OpenXR mode,
on Windows in OpenXR mode (D3D11). VRChat on SteamVR's OpenVR never loads it;
then Jarvis asks SteamVR for a screenshot, through the host's SteamVR
connection, and falls back to VRChat's desktop window. The host installs it with
`jarvis::vr_capture::install(library)`; VR apps load it at their next start.
Setting `DISABLE_JARVIS_VR_CAPTURE=1` for an app keeps it out.

## License

MIT; see [LICENSE.md](LICENSE.md).
