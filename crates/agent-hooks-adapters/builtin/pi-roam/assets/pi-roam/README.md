# agent-hooks

Forwards Pi Roam session, prompt, run, and tool lifecycle events to `agent-hooks`
via `agent-hooks hook pi-roam --event <Event>` over stdin JSON.

Staged by `agent-hooks install --harness pi-roam` into
`~/.config/pi/plugins/agent-hooks/`. Remove it with
`agent-hooks uninstall --harness pi-roam`.

Restart Pi Roam, or apply the plugin on its Plugins page, after installing or
updating it.
