# Examples

Recipes for agents in a VM of their own. They log in with your subscription as they do outside, no API key needed, and see only the folder they were started in and the hosts in the recipe.

These are examples of how to use pocketbox, not a part of it. The programs are downloaded from their makers when you run `pocketbox pack`, in the versions named in the recipe, and have their own licences and terms: check those before you pass on an executable with one inside, or let it work for others.

## Codex

```sh
cd examples/codex
pocketbox pack                       # downloads 144 MB the first time
./codexbox login --device-auth       # once: open the address, enter the code
./codexbox
```

It asks nothing before it runs commands and changes files (`config.toml`), so commit your work before you start it in a folder that matters. Without the screen, for scripts and cron:

```sh
./codexbox exec --skip-git-repo-check "what is in this folder?"
```

## Claude Code

```sh
cd examples/claude
pocketbox pack                       # downloads 157 MB the first time
./claudebox auth login               # once: open the address, paste the code
./claudebox
```

## Good to know

- To work on a project, start the executable from its folder: `cd ~/project && ~/boxes/codexbox`. Inside that is always `/work`, so a program that remembers which folders to trust does not tell one project from another.
- The login belongs to the executable at its path. Making it again in the same place keeps the login; moving it means logging in again.
- `./codexbox resume --last` and `./claudebox --continue` go on with the last conversation.
- One executable runs once at a time.
- There is no `git`, Node or compiler inside. Add them with `run = ["apk add git nodejs"]` and `alpinelinux.org` in `build.allow-hosts`, and the hosts the agent needs for its work in `start.allow-hosts`.
- For another version change it in the recipe, with its checksum. The Linux inside is arm64 with musl on every system.

## Chat page

A page in the browser for `codexbox`, with Python 3 and nothing else:

```sh
cd examples/chat-ui
python3 server.py --work ~/project   # then open http://localhost:8765
```

It shows how another program uses such an executable: `codexbox --pocketbox exec … -- codex exec --json`, one JSON event a line. The folder is read-only until you tick the box. The page has no login and is for this computer only.
