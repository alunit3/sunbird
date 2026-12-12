# OrionQuests

Discord quest automation for Sunbird, ported from
[nyxxbit/discord-quest-completer](https://github.com/nyxxbit/discord-quest-completer)
(`v4.11.7`), MIT.

Enrolls quests, advances the task types this host can actually complete, and
optionally claims rewards.

## What it completes

| Task | Method | Status |
| --- | --- | --- |
| `WATCH_VIDEO`, `WATCH_VIDEO_ON_MOBILE` | `POST /quests/{id}/video-progress`, 7–9.5 s cadence | Works |
| `PLAY_ACTIVITY` | `POST /quests/{id}/heartbeat` with a locally built `stream_key`, 19–22 s cadence | Works |
| `ACHIEVEMENT_IN_ACTIVITY` | heartbeat probe; optional OAuth → proxy ticket → two `discordsays.com` POSTs | Probe always, bypass behind a setting |
| Enroll / claim | `POST /quests/{id}/enroll`, `POST /quests/{id}/claim-reward` | Works; claim can raise a captcha |
| `PLAY_ON_DESKTOP` | needs a fake running game in the client's stores | Detected and skipped |
| `STREAM_ON_DESKTOP` | needs Go Live plus a second voice member | Detected and skipped |
| `ACHIEVEMENT_IN_GAME`, `PLAY_ON_XBOX`, `PLAY_ON_PLAYSTATION` | no automatable path | Detected and skipped |

Sunbird's WebAssembly surface has no gateway presence write and no quest store
patch, so a game or stream quest cannot be completed from this plugin. It says
so in `/orion status` instead of failing silently.

## Settings

- **Start on load** — run the engine at plugin load; otherwise use `/orion start`.
- **Enroll quests** — accept a quest before running it.
- **Orb quests only** — ignore quests without an Orb reward.
- **Parallel game quests** — activity/achievement quests run at once, 1–3.
- **Parallel video quests** — video quests run at once, 1–4.
- **Claim rewards** — claim automatically after completion (may show a captcha).
- **Achievement bypass** — allow the OAuth/proxy-ticket/`discordsays` path.
- **Verbose log** — log every task write.
- **Notify** — toast on completion.

## Status panel

While the engine runs, a card sits above the account row in the channel list:
the unfinished and finished counts, the quest closest to completion, an
overall progress bar, and a Stop button. It disappears when the engine stops.

Sunbird's plugin UI has no free-floating window, so this user panel is the
closest native equivalent of the upstream dashboard. A draggable overlay would
need a native patch rather than a WebAssembly plugin.

To see the card without starting the engine, from the debug shell:

```
POST /plugins/orion-quests/press
{"key": "preview"}
```

It shows the preview for 15 seconds and sends no Discord requests.

## Commands

```
/orion start
/orion stop
/orion status
/orion preview
/orion claim [quest id or name fragment]
/orion pause <quest id or name fragment>
/orion resume <quest id or name fragment>
```

`/orion claim` clears a captcha or terminal claim error for the named quest (or
every completed quest) and tries the claim once. The quest stays out of
automatic claims until you run it.

## Install

From the repository root, build and pack the component:

```
cargo run --release -p plugin-pack -- plugins/orion-quests --out dist
```

`plugin-pack` builds the plugin workspace with the pinned nightly toolchain
and `rust-src` (rustup fetches both on the first build), runs binaryen's
`wasm-opt` (set `WASM_OPT` to its path if it is not on `PATH`), wraps the
module as a WebAssembly component, and writes `dist/orion-quests.wasm`. Cargo
alone emits a module the host cannot open, so install the packed file, not the
build artifact.

On Windows, the local plugin directory is:

```
%LOCALAPPDATA%\DiscordPhoenix\sunbird\plugins\orion-quests.wasm
```

That path is Windows-only. On other desktop platforms, install the packaged
file from Sunbird's plugin manager (catalog or a local file), which writes it to
that platform's plugin directory.

Then enable **OrionQuests** in Sunbird's plugin list and restart the client.
The plugin requests the `discord-write` and `http` grants; `http` is used only
for the two `discordsays.com` achievement POSTs.

## Port scope and changes

The upstream engine reads Vencord's `QuestStore` and patches
`RunningGameStore`; neither exists here. This port discovers quests with an
authenticated `GET /quests/@me` (upstream has no REST quest-list call), keeps
the upstream request bodies and cadence, and implements its own reserved-slot
request pacing/retry layer. The scheduler and UI are rewritten for Sunbird's
WIT surface.

Every Discord write is bound to the run that queued it: a stop or an account
switch bumps the generation and the write is dropped instead of sent. The
achievement flow also pins the account for its whole chain, checking it before
each request and again after every wait, and it records the pre-flow OAuth
grants in plugin storage before authorizing. Cleanup attributes new grants by
comparing the application's grant list before and after the flow, the closest
attribution the REST surface offers. If a cleanup cannot finish (client exit,
failed listing, or a failed delete), the record survives the session and the
plugin retries it on the next load or account switch, with a warning naming the
application whose grant may remain.

## Licence

MIT. See `LICENSE`.

- OrionQuests, Copyright (c) 2026 nyxxbit
- Portions Copyright (c) 2026 Gabriel Bertolassi
- Sunbird port by `alunit3`
