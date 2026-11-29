# Browse a world's instances

The user asks about other instances of the world they're in, or of any
world ("are there busier instances here?", "how busy is The Black Cat?",
"take me to the biggest EU instance of Midnight Rooftop").

1. Call world_instances, with the world if the user named one, else without
   (the world they're in).
2. Answer in one sentence: how many public instances there are and how busy
   the top ones are, such as "Three public instances: 20, 8 and 3 players."
   Mention the user's own instance if it's listed. Never read out locations
   or ids.
3. If the user asked to go to one (busiest, a region, a size), call join
   with that instance's location and say where you sent them. Pick for them
   only when they said how; otherwise offer.
