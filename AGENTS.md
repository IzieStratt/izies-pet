# Setting up this bot

A Slack bot written in Rust. It posts what its owner is listening to and playing, sends a bedtime message and a daily review, and manages ping groups (Slack user groups). It connects over Socket Mode, so it needs no public URL or open port.

If you are an agent: do the steps in order, do the file edits and commands yourself, and ask the user only for what you can't get (tokens, IDs, which features they want).

## Setup

### 1. Ask what they want

| Feature | Needs in `.env` | Needs in `config.yaml` |
| --- | --- | --- |
| The bot itself | `SLACK_BOT_TOKEN`, `SLACK_APP_TOKEN` | `slack.userid`, `slack.admin_user`, `slack.channel` |
| Music posts | `LASTFM_API_KEY`, or the three `SPOTIFY_*` values | `slack.lastfm_user` (Last.fm only) |
| Steam posts | `STEAM_API_KEY` | `slack.steam_id` |
| Slack status updates, deleting your own messages | `SLACK_USER_TOKEN` | nothing |
| Ping groups | nothing | `slack.autojoin_ping_group_ids`, `autojoin.monitor_channels` |
| Coding time in the daily review | `HACKATIME_API_KEY` | `slack.hackatime_user` |
| Error and memory alerts | nothing | `health_monitor.channel_id` |

Music and Steam stay off until their keys are set. To turn off the others, set these to `false` in `config.yaml`: `settings.eepy_enabled` (bedtime message), `eepy_status.auto_enabled` (bedtime status), `settings.daily_review_enabled`, `autojoin.enabled`, `health_monitor.enabled`.

### 2. Create the Slack app

The user does this in a browser:

1. Go to <https://api.slack.com/apps>, then **Create New App > From a manifest**. Pick the workspace and paste `slack-manifest.yaml`. Change the two `my pet` names first if they want another name.
2. **Basic Information > App-Level Tokens > Generate**, with the `connections:write` scope. This is `SLACK_APP_TOKEN` (`xapp-`).
3. **Install App > Install to Workspace**. Some workspaces need an admin to approve it. The **Bot User OAuth Token** is `SLACK_BOT_TOKEN` (`xoxb-`), and the **User OAuth Token** is `SLACK_USER_TOKEN` (`xoxp-`, optional).

### 3. Install what it builds with

- macOS: `brew install rustup freetype pkgconf && rustup default stable`
- Debian or Ubuntu: `sudo apt-get install build-essential pkg-config libfreetype-dev`, then Rust from <https://rustup.rs>

### 4. Fill in the settings

1. `cp .env.example .env && chmod 600 .env`, then have the user put the tokens in `.env`.
2. Fill in the `slack` section at the top of `config.yaml` and set `settings.timezone`. The comments say what each value is and how to find Slack IDs.

If they plan to pull updates or push a fork, put their values in `config.local.yaml` instead. It has the same layout, wins over `config.yaml` and is ignored by git. Only include the keys that change:

```yaml
slack:
  userid: "U0123456789"
  admin_user: "U0123456789"
  channel: "C0123456789"
settings:
  timezone: "Europe/London"
```

Where the optional keys come from:

- Last.fm: <https://www.last.fm/api/account/create>. Spotify users can connect Spotify to Last.fm and use this, which is much easier than a Spotify refresh token.
- Spotify: an app at <https://developer.spotify.com/dashboard>, and a refresh token from the authorization code flow with the scopes `user-read-recently-played` and `user-read-currently-playing`.
- Steam: <https://steamcommunity.com/dev/apikey>. The Steam profile's game details must be public.

### 5. Run it

```sh
./start.sh
```

It checks the setup, builds and starts the bot. The first build takes the longest. Then, in Slack:

1. Invite the bot to every channel in the config (`/invite @my pet`).
2. Run `/iz help`. If it answers, the bot works.
3. Run `/iz stalkers` to see whether music and Steam are running.

### 6. Keep it running (optional, Linux)

Build it once with `./start.sh`, then create `/etc/systemd/system/izies-pet.service` with the right user and paths:

```ini
[Unit]
Description=izie's pet
After=network-online.target
Wants=network-online.target

[Service]
User=YOU
WorkingDirectory=/path/to/izies-pet
ExecStart=/path/to/izies-pet/rust/target/release/izies-pet
Restart=on-failure
RestartSec=5

[Install]
WantedBy=multi-user.target
```

`sudo systemctl enable --now izies-pet` starts it, and `journalctl -u izies-pet -f` shows the log.

## Things to avoid

- **Don't commit or paste tokens.** They belong only in `.env`, never in `config.yaml`, a commit, an issue or a chat. If one leaks, revoke it in the Slack app settings and make a new one.
- **Don't run two copies with the same tokens.** Slack splits events between them, so commands seem to fail at random. Stop the old one first.
- **Don't add people to `admin_users` lightly.** They can run commands that act with the owner's user token.
- **Don't start it from another folder.** It reads `.env` and `config.yaml` from the current folder and saves its state files there. `start.sh` handles this.
- **Don't delete `*_state.json`, `daily_stats.json` or `listens.db`** unless you want to lose the current sessions, stats or listening history.
- **Don't rename `/iz` only in Slack.** The code checks for that exact name in `rust/src/slack/iz.rs`.
- **Don't give the music, Steam and bedtime statuses the same emoji.** The bot recognises its own status by its emoji. Custom emojis work only if the workspace has them.
- **Don't remove the `{placeholders}`** from messages in `config.yaml`; the bot fills them in.

## If something is wrong

| Problem | Fix |
| --- | --- |
| `SLACK_..._TOKEN is not set` | Fill it in in `.env` and check that you are in the repo folder |
| `/iz` says the app did not respond | The bot isn't running, or Socket Mode is off |
| "nuh uh" | Your ID isn't in `slack.admin_user` or `slack.admin_users` |
| `not_in_channel` or `channel_not_found` | Invite the bot to the channel and check the ID |
| `missing_scope` | Compare the app's scopes with `slack-manifest.yaml`, then reinstall the app |
| Ping groups don't change | User groups need a paid Slack plan, and the workspace must let the app edit them |
| No music or Steam posts | Check the key and the username or ID, then `/iz stalkers` |
| FreeType or `pkg-config` build error | Repeat step 3 |

Restart the bot after changing `.env` or `config.yaml`.

## Changing the code

- `rust/src/features/` has one module per feature, listed in `mod.rs`. `rust/src/slack/` talks to Slack, and `rust/render/` does the image work.
- Default messages are in `config.yaml`, with fallbacks in the code.
- Run the tests with `cd rust && cargo test --workspace --profile ci-test`. They never contact Slack. Some of them read `config.yaml`, so put your own message changes in `config.local.yaml`.
- The license is AGPL-3.0: if other people use your modified version over a network, you must offer them its source.
