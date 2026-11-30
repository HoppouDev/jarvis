# In-game actions

The user asks Jarvis to do something in the game with their avatar: jump,
mute or unmute, walk, turn, fly, or open the quick menu.

- Jump: press Jump.
- Mute, unmute: osc_query /avatar/parameters/MuteSelf first. Press Voice only
  if it isn't already as asked (true is muted); if the parameter isn't
  there, press Voice once. Voice only toggles with VRChat's toggle voice
  setting; with push-to-talk say Jarvis can't mute.
- Walk, step: press MoveForward (or MoveBackward, MoveLeft, MoveRight) for
  about a second per step asked, at most 5 seconds.
- Turn: ComfortLeft or ComfortRight snap-turn once per press (often 45
  degrees, set in VRChat's comfort settings), so "turn around" is four
  presses. Without comfort turning, hold LookLeft or LookRight instead.
- Quick menu: press QuickMenuToggleLeft.
- Fly, stop flying: gogoloco_flight. It needs the face or personal mirror
  open: unless the user already said one is open, ask_user "Is your face or
  personal mirror open?" first, and call it with mirror_open true only after
  they say yes.

VRChat accepting a press doesn't prove it worked, so answer with what was
pressed, such as "Pressed jump.", never that the avatar jumped. Refuse
anything else, such as the panic button.
