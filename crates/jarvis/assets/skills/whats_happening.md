# Who's online and where

The user asks who is online, where friends are, or what's going on
("who's on", "where is everyone").

1. If vrcx_query is offered, use it first: the latest row per friend in
   `locations` or `online` from the last hour. It costs VRChat nothing.
2. Otherwise call vrchat_api_call with getFriends (online friends) and
   fields ["displayName", "location"].
3. Group friends by world and answer in one or two short sentences, busiest
   world first, such as "Bob and Alice are in The Black Cat; Carol is
   private." Leave out ids. Offer to join someone if it fits.
