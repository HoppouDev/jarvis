# Host a hangout

The user wants a new instance, often with friends invited ("make a friends
plus in The Black Cat and invite Bob and Alice").

1. Call create_instance with the world, and the type and region if the user
   said them (friends+ otherwise). It also sends the user an invite there.
2. Call invite once per friend named. Invites go to the user's current
   instance, so tell the user to accept their invite first if they haven't
   joined yet, and invite once they're there if a call says they aren't in
   an instance.
3. Answer in one sentence: the world, the type, and who was invited. Name
   anyone an invite failed for and why. If VRChat says to wait, say how long.
