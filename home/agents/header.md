# Global agent instructions: generated file, do not edit

This file is generated. `machine sync` (hourly, or run it by hand) rebuilds it and overwrites any local edit. The same content is written to `~/.codex/AGENTS.md`, `~/.claude/CLAUDE.md` and `~/.config/opencode/AGENTS.md` on every machine managed by chelokot/machine. Antigravity caps each rule file at 24,000 bytes, so it gets the same content in two files: sources 1 and 2 in `~/.gemini/GEMINI.md`, the rest in `~/.gemini/AGENTS.md`.

Sources, concatenated in this order:
1. `home/agents/header.md` in github.com/chelokot/machine (public; working clone ~/Documents/Projects/system/machine): this header
2. `home/agents/AGENTS.md` in the same repo: the shareable rules
3. `home/agents/answers.md` in the same repo: how to answer, check and finish, shareable too
4. `ENVIRONMENT.md` in github.com/chelokot/agents-private (private; working clone ~/Documents/Projects/system/agents-private): my setup, machines, where to run what
5. `AGENTS.md` in the same private repo: projects and work

To change a rule: edit the source in its working clone, commit, push to main, then run `machine sync`. Never edit the checkouts under `~/.local/share/` that sync uses.
Put a rule in `home/agents/AGENTS.md` only if it is shareable as a prompt anyone can use: no names, employers, colleagues, hosts, paths, emails or passwords. This header and the shareable rules together must stay under 24,000 bytes; the build fails otherwise.

