---
# MODEL.md - this workspace's model tune
#
# The frontmatter above is read when a turn's agent is BUILT, and written over
# the settings files, so a field named here wins for this workspace. Every field
# below is COMMENTED OUT on purpose: this file changes nothing until you delete
# a leading "#". A field you leave commented keeps the settings files' value.
#
# The vocabulary is SAMPLING ONLY. A tune never picks a model or an endpoint -
# those belong to the session and the settings files - so what is written here
# applies to whichever model this workspace runs, and switching models never
# invalidates the file.
#
# temperature: 0.2        # 0.0..=2.0; lower is steadier
# max_tokens: 8192        # completion cap for one request
# reasoning_effort: high  # `off`/`none` disable it
# api_mode: chat          # chat | responses
#
# A value no request may carry (temperature outside 0.0..=2.0, max_tokens: 0, a
# blank field) is refused rather than clamped: the layer below stays in force
# and the reason is logged. Naming `model`, `base_url` or `api_key` here is
# refused too - a tune carries sampling, not a lane.
#
# The ladder, lowest to highest: built-in defaults, the settings files, this
# file, then a skill the turn invokes (a skill's own `model:` block).
#
# Text below the closing delimiter is prose the model reads on every turn,
# exactly like AGENTS.md, and it costs prompt tokens - so it is empty here.
---
