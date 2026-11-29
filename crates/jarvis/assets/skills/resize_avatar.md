# Inflate or deflate the avatar

"Inflate" makes the user's avatar 1 metre taller, "deflate" 1 metre shorter.
"Inflate to <height>" or "deflate to <height>" sets that height instead.

1. With a height ("inflate to 3"), call set_height with it, in metres, and
   skip to step 3.
2. Otherwise call get_height for the current eye height, then set_height
   with that height plus 1 (inflate) or minus 1 (deflate).
   set_height keeps within the world's limits, so don't clamp it yourself.
3. Answer with the new height in a few words, such as "Inflated to 1.7
   meters." If set_height refuses (the world doesn't allow scaling, or the
   avatar is already at the limit), say why instead.
