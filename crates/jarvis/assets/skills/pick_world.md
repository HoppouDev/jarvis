# Pick a world

The user wants somewhere to go without naming a world ("somewhere chill for
three", "a horror world").

1. If vrcx_query is offered, look at worlds the user visited (`visits`) for
   one that fits.
2. Otherwise call vrchat_api_call with getFavoritedWorlds, then searchWorlds
   with a short search term if no favourite fits. Ask for only the fields
   ["id", "name", "capacity"].
3. Suggest one world in a sentence and ask whether to open an instance. If
   the user already said to go there, follow the host_hangout steps with
   create_instance.
