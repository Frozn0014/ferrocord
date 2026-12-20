# Files

- [Built-in plugins](built-in-plugins.md)
- [MessageLogger, ReviveDeleted and EditHistory](message-logging-and-ghosts.md) - How MessageLogger caches messages, logs deletes and edits, turns deletes into on-screen ghosts (ReviveDeleted), renders edit history with or without the overlay, and how ghosts are cleared through the proxy link and an injected MESSAGE_DELETE.
- [Plugin API and dispatch rules](plugin-api.md) - The Plugin trait and Action enum, which hooks are first-wins and which run for every plugin, ordering constraints, config gating, READY delivery to disabled plugins, and the steps and rules for adding a plugin.
