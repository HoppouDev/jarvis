# Join a friend

The user wants to go where a friend is ("take me to Bob", "join Alice").

1. Call join with the friend's name.
2. If join says the instance is private, call request_invite for that friend
   instead and say you asked them.
3. If the friend is offline or between worlds, say so; don't request an
   invite.
4. Answer in a few words, such as "Sent you an invite to Bob's instance."
