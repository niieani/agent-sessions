# T3 Thread links name the machine by Machine id

The Augmentation fallback for `session-t3-thread` first wrote the Projection winner Host name (`<Host>:<thread>`). A Session Lead's T3 Origin, and the systems that resolve these references, name the machine by a short Machine id instead, which can differ from the Host name. One field then mixed two naming schemes, and Host-named references did not resolve.

A `host-machine-ids` Name Table now maps Host name → Machine id, inline as `[views.host-machine-ids]` or from a Name Table file, so the notes system that already owns machine identity generates it. An unmapped Host keeps its name. The Archive keeps no per-Host Machine id setting of its own, which would duplicate the notes system's catalog.

Digests are unaffected; Transcripts whose link came from the fallback change their prefix on the next Render.
